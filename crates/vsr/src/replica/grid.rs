//! Grid repair and the scrubber (document 02 section 5, Grid repair).
//!
//! The replica owns the shard's [`Grid`]. The state machine writes its
//! blocks through it ([`StateMachine::write`]), and its caller reads them
//! with [`Replica::read_block`]. A read that fails its checks queues the
//! block for repair and waits; once a peer's copy is written back, the read
//! is submitted again. A scrubber reads every block the state machine
//! names, one each [`SCRUB_INTERVAL`], and queues those that fail.
//!
//! Repair asks one peer at a time with request_block, by (address,
//! checksum), as WAL repair does: one request in flight, sent to the next
//! peer when no answer comes within a heartbeat interval. A peer answers
//! with block, the block as it read it, checked, or with the checksum alone
//! when it does not hold the block whole ("not available"). A block is
//! written back only if it passes every check of a read against the
//! reference asked for. When every other replica answered "not available",
//! no copy can repair the block: each read waiting for it fails with
//! [`GridError::Unrepairable`], never with doubtful bytes, and the replica
//! counts it.
//!
//! The scrubber only reads, and repair writes back exactly the bytes the
//! reference names, so neither changes what the grid holds: replicas with
//! different scrub positions hold the same blocks. Each replica starts its
//! tour at an origin derived from its group and index, and keeps it, so a
//! block is read once per cycle whatever its place.
//!
//! A replica that loads a checkpoint, by state sync or after a restart,
//! reads its root block for itself, repaired like any other, and restores
//! the state from it; then the scrubber makes one tour of every block the
//! state names without waiting between reads, and the sync ends once each
//! was read whole or written back from a peer's copy.

use std::collections::VecDeque;

use granite_base::checksum::checksum;
use granite_base::header::{Command, Header};
use granite_io::message_pool::Message;
use granite_io::{Full, Io, Zone};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, Reference};

use super::{Busy, CHECKSUM, MILLISECOND, Replica};
use crate::state_machine::StateMachine;
use crate::timeout::Timeout;

/// Reads of the caller's outstanding at once.
pub const READS_MAX: usize = 4;
/// Damaged blocks queued for repair; the scrubber leaves room for one per
/// read of the caller's.
const QUEUE_MAX: usize = 16;
/// The scrubber reads one block each interval: 100 blocks, 12.5 MiB, a
/// second, so a full scrub of a 1 TiB grid (8,388,608 blocks) takes
/// 83,886 s, 23 h 18 min.
pub const SCRUB_INTERVAL: u64 = 10 * MILLISECOND;
/// The body of a request_block: the checksum, then the block type.
const REQUEST: usize = CHECKSUM + 1;

/// Why [`Replica::read_block`] returns no block.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridError {
    /// The block failed its checks here, and every other replica answered
    /// that it does not hold it whole: no copy can repair it.
    Unrepairable,
}

/// A block a read found damaged, to be repaired from a peer.
struct Damaged {
    reference: Reference,
    kind: BlockType,
    /// The replicas that answered "not available", a bit each.
    missing: u64,
    /// A peer's copy is being written back.
    installing: bool,
}

/// A read of the caller's, or the replica's own of a checkpoint's root
/// block: in flight, or waiting for repair.
struct Read {
    reference: Reference,
    kind: BlockType,
    submitted: bool,
    own: bool,
}

/// The grid and what repairs it.
pub(super) struct GridRepair {
    grid: Grid,
    queue: VecDeque<Damaged>,
    reads: Vec<Read>,
    /// Reads finished, for the caller to take, oldest first.
    done: VecDeque<(Reference, Result<Message, GridError>)>,
    /// The block the state machine asked to write: its buffer, address,
    /// type and whether it is a checkpoint's root, until it is submitted;
    /// then `None`, with `writing` naming whether it is a root.
    pending: Option<(Message, u64, BlockType, bool)>,
    writing: Option<bool>,
    /// While the scrubber tours a checkpoint the replica loads: whether no
    /// block of this tour turned out unrepairable.
    tour: Option<bool>,
    /// Per replica: the block being read to answer its request_block.
    serving: Vec<Option<(Reference, bool)>>,
    /// The request_block in flight: the block and the peer asked.
    asked: Option<(Reference, u8)>,
    resend: Timeout,
    attempt: u32,
    scrub: Timeout,
    /// The scrubber's place: the tour starts at `origin`, and `position`
    /// of this cycle's `count` blocks are read.
    origin: u64,
    position: u64,
    count: u64,
    scrubbing: Option<(Reference, BlockType)>,
    cycles: u64,
    found: u64,
    repaired: u64,
    refused: u64,
    unrepairable: u64,
}

impl GridRepair {
    /// The grid of replica `replica` of `group`, of `count` replicas, using
    /// the tags from `tag`.
    pub(super) fn new(
        tag: u64,
        group: u32,
        replica: u8,
        count: usize,
        heartbeat: u64,
        now: u64,
    ) -> Self {
        // The caller's reads and the replica's own, the scrubber's, one per
        // peer served, the state machine's write and the blocks written back.
        let ops = READS_MAX + 2 + count + 4;
        let salt = [group.to_le_bytes().as_slice(), &[replica]].concat();
        let mut scrub = Timeout::new(SCRUB_INTERVAL, 0, group, replica, 4);
        scrub.start(now);
        GridRepair {
            grid: Grid::new(tag, u32::try_from(ops).expect("fits")),
            queue: VecDeque::with_capacity(QUEUE_MAX),
            reads: Vec::with_capacity(READS_MAX),
            done: VecDeque::with_capacity(READS_MAX),
            pending: None,
            writing: None,
            tour: None,
            serving: vec![None; count],
            asked: None,
            resend: Timeout::new(heartbeat, 0, group, replica, 5),
            attempt: 0,
            scrub,
            origin: checksum(&salt) as u64,
            position: 0,
            count: 0,
            scrubbing: None,
            cycles: 0,
            found: 0,
            repaired: 0,
            refused: 0,
            unrepairable: 0,
        }
    }

    pub(super) fn owns(&self, tag: u64) -> bool {
        self.grid.owns(tag)
    }

    /// Whether the state machine's last block is not yet written.
    pub(super) fn writing(&self) -> bool {
        self.pending.is_some() || self.writing.is_some()
    }

    /// Whether no block of the state machine's is being written and no read
    /// of the caller's or the replica's own is outstanding: a sync may then
    /// replace the state.
    pub(super) fn idle(&self) -> bool {
        !self.writing() && self.reads.is_empty()
    }

    fn queued(&self, reference: Reference) -> Option<usize> {
        self.queue.iter().position(|d| d.reference == reference)
    }
}

/// The block type of code `code`, if any.
fn block_type(code: u8) -> Option<BlockType> {
    use BlockType::*;
    [Manifest, FreeSet, ClientSessions, PartHeader, PartData]
        .into_iter()
        .find(|&kind| kind as u8 == code)
}

impl<S: StateMachine> Replica<'_, S> {
    /// Reads the block `reference` names, of type `kind`. Its result comes
    /// from [`Replica::take_read`]: the block, checked, or
    /// [`GridError::Unrepairable`]. Refused with [`Busy`] while
    /// [`READS_MAX`] reads are outstanding or no buffer is free.
    pub fn read_block<I: Io>(
        &mut self,
        io: &mut I,
        reference: Reference,
        kind: BlockType,
    ) -> Result<(), Busy> {
        // A syncing replica serves no reads.
        if self.sync.is_some() {
            return Err(Busy);
        }
        let g = &mut self.grid;
        if g.reads.len() + g.done.len() >= READS_MAX {
            return Err(Busy);
        }
        g.reads.push(Read {
            reference,
            kind,
            submitted: false,
            own: false,
        });
        let last = g.reads.len() - 1;
        if g.queued(reference).is_none() && !self.submit_read(io, last) {
            self.grid.reads.pop();
            return Err(Busy);
        }
        Ok(())
    }

    /// A read of [`Replica::read_block`] that finished, oldest first.
    pub fn take_read(&mut self) -> Option<(Reference, Result<Message, GridError>)> {
        self.grid.done.pop_front()
    }

    /// Blocks written back from a peer's copy.
    pub fn grid_repaired(&self) -> u64 {
        self.grid.repaired
    }

    /// Blocks offered by peers that were not the ones asked for.
    pub fn grid_refused(&self) -> u64 {
        self.grid.refused
    }

    /// Blocks no replica could repair (each read of one fails with
    /// [`GridError::Unrepairable`]).
    pub fn grid_unrepairable(&self) -> u64 {
        self.grid.unrepairable
    }

    /// Damaged blocks the scrubber found, and the cycles it finished.
    pub fn scrub_found(&self) -> u64 {
        self.grid.found
    }

    pub fn scrub_cycles(&self) -> u64 {
        self.grid.cycles
    }

    /// The index of the block the scrubber reads next, in the state
    /// machine's list.
    pub fn scrub_position(&self) -> u64 {
        let (g, count) = (&self.grid, self.grid.count.max(1));
        (g.origin % count + g.position) % count
    }

    /// What the grid's repair holds, for a checker's report: the caller's
    /// reads (address, in flight), the damaged blocks (address, peers that
    /// answered "not available", being written back) and the request in
    /// flight.
    pub fn grid_state(&self) -> String {
        let g = &self.grid;
        let reads: Vec<_> = (g.reads.iter())
            .map(|r| (r.reference.address, r.submitted))
            .collect();
        let queue: Vec<_> = (g.queue.iter())
            .map(|d| (d.reference.address, d.missing, d.installing))
            .collect();
        let asked = g.asked.map(|(r, to)| (r.address, to));
        format!("reads {reads:?}, damaged {queue:?}, asked {asked:?}")
    }

    /// Whether a fetching replica has still to fetch `reference`, for a
    /// checker: queued for repair, read by the tour now, not yet reached by
    /// this pass of the tour, or any block before the root is read.
    pub fn unfetched(&self, reference: Reference) -> bool {
        let g = &self.grid;
        if !self.fetching() {
            return false;
        }
        if g.tour.is_none() || g.queued(reference).is_some() {
            return true;
        }
        if g.scrubbing.is_some_and(|(r, _)| r == reference) {
            return true;
        }
        let count = g.count.max(1);
        (0..self.state_machine.blocks().min(g.count)).any(|i| {
            self.state_machine.block(i).0 == reference
                && (i + count - g.origin % count) % count >= g.position
        })
    }

    /// Submits read `i` of the caller's, unless its block is busy; returns
    /// whether it is in flight.
    fn submit_read<I: Io>(&mut self, io: &mut I, i: usize) -> bool {
        let g = &mut self.grid;
        let Read {
            reference, kind, ..
        } = g.reads[i];
        if g.grid.writing(reference.address) {
            return false;
        }
        let Some(buffer) = self.pool.acquire() else {
            return false;
        };
        g.reads[i].submitted = g.grid.read(io, reference, kind, buffer).is_ok();
        g.reads[i].submitted
    }

    /// After op execution: the block the state machine writes, if any, in
    /// `buffer`.
    pub(super) fn grid_write<I: Io>(&mut self, io: &mut I, mut buffer: Message) {
        assert!(!self.grid.writing(), "one block at a time");
        let bytes = buffer.bytes_mut().expect("only handle");
        // A pool buffer holds its last user's bytes: what the state machine
        // leaves unwritten must be the same on every replica.
        bytes[..BLOCK_SIZE].fill(0);
        if let Some((address, kind)) = self.state_machine.write(&mut bytes[..BLOCK_SIZE]) {
            self.grid.pending = Some((buffer, address, kind, false));
            self.grid_pump(io);
        }
    }

    /// At a checkpoint: the state's root block, if it has one, in `buffer`.
    /// Returns whether it is being written.
    pub(super) fn grid_root<I: Io>(&mut self, io: &mut I, mut buffer: Message) -> bool {
        assert!(!self.grid.writing(), "one block at a time");
        let bytes = buffer.bytes_mut().expect("only handle");
        bytes[..BLOCK_SIZE].fill(0);
        let Some((address, kind)) = self.state_machine.checkpoint(&mut bytes[..BLOCK_SIZE]) else {
            return false;
        };
        self.grid.pending = Some((buffer, address, kind, true));
        self.grid_pump(io);
        true
    }

    /// Loads the checkpoint whose root block is `root`, at the replica's
    /// commit_min: reads the root for itself, then tours every block the
    /// state names (the module's comment).
    pub(super) fn fetch<I: Io>(&mut self, io: &mut I, root: Reference) {
        assert!(self.grid.idle() && self.grid.tour.is_none());
        if root.address == 0 {
            return self.tour_start(io); // A state with nothing to restore.
        }
        self.grid.reads.push(Read {
            reference: root,
            kind: BlockType::Manifest,
            submitted: false,
            own: true,
        });
        self.grid_pump(io);
    }

    /// Starts the scrubber's tour of the loaded state's blocks, at once.
    fn tour_start<I: Io>(&mut self, io: &mut I) {
        let g = &mut self.grid;
        g.tour = Some(true);
        g.position = 0;
        g.count = self.state_machine.blocks();
        self.tour(io);
    }

    /// The tour's next read, as soon as the last is done; once every block
    /// of it was read whole or written back, the sync ends. A tour that met
    /// an unrepairable block starts again.
    fn tour<I: Io>(&mut self, io: &mut I) {
        let Some(clean) = self.grid.tour else {
            return;
        };
        if self.grid.position < self.grid.count {
            return self.scrub(io);
        }
        let g = &mut self.grid;
        if g.scrubbing.is_some() || !g.queue.is_empty() {
            return;
        }
        if !clean {
            g.tour = Some(true);
            g.position = 0;
            g.count = self.state_machine.blocks();
            return;
        }
        g.tour = None;
        self.synced(io);
    }

    /// Submits what waited for a free slot, a buffer or its block to be
    /// idle: the state machine's write and the reads repaired.
    pub(super) fn grid_pump<I: Io>(&mut self, io: &mut I) {
        let g = &mut self.grid;
        if let Some((buffer, address, kind, root)) = g.pending.take() {
            if g.grid.busy(address) {
                g.pending = Some((buffer, address, kind, root));
            } else {
                match g.grid.write(io, address, kind, buffer) {
                    Ok(_) => {
                        g.writing = Some(root);
                        // A peer's copy of the block this one replaces is no
                        // longer wanted there.
                        g.queue
                            .retain(|d| d.installing || d.reference.address != address);
                    }
                    Err(Full(buffer)) => g.pending = Some((buffer, address, kind, root)),
                }
            }
        }
        for i in 0..self.grid.reads.len() {
            let read = &self.grid.reads[i];
            if !read.submitted && self.grid.queued(read.reference).is_none() {
                self.submit_read(io, i);
            }
        }
        self.tour(io);
    }

    /// A completion of the grid's.
    pub(super) fn on_grid<I: Io>(&mut self, io: &mut I, completion: granite_io::Completion) {
        match self.grid.grid.complete(completion) {
            Event::Written { reference } => {
                let g = &mut self.grid;
                if let Some(i) = g
                    .queue
                    .iter()
                    .position(|d| d.installing && d.reference == reference)
                {
                    g.queue.remove(i);
                    g.repaired += 1;
                } else {
                    let root = g.writing.take().expect("a block the state machine wrote");
                    self.state_machine.written(reference);
                    match root {
                        true => self.checkpoint_written(io, reference),
                        false => {
                            // A checkpoint's root follows its op's block.
                            self.take_checkpoint(io);
                            self.execute(io);
                        }
                    }
                }
            }
            Event::Read { reference, result } => self.on_block_read(io, reference, result),
            Event::Chunk { .. } => unreachable!("the replica reads whole blocks"),
        }
        self.grid_pump(io);
    }

    /// A read of `reference` finished: a read of the caller's, the
    /// scrubber's, or one to answer a peer, in that order of claim.
    fn on_block_read<I: Io>(
        &mut self,
        io: &mut I,
        reference: Reference,
        result: Result<Message, grid::ReadError>,
    ) {
        let fetching = self.fetching();
        let g = &mut self.grid;
        if let Some(i) = g
            .reads
            .iter()
            .position(|r| r.submitted && r.reference == reference)
        {
            match result {
                Ok(block) if g.reads[i].own => {
                    g.reads.swap_remove(i);
                    let content = &block.bytes()[HEADER_SIZE..BLOCK_SIZE];
                    (self.state_machine).restore(self.commit_min, reference, content);
                    self.tour_start(io);
                }
                Ok(block) => {
                    assert!(!fetching, "a syncing replica serves no reads");
                    g.reads.swap_remove(i);
                    g.done.push_back((reference, Ok(block)));
                }
                Err(_) => {
                    g.reads[i].submitted = false;
                    let kind = g.reads[i].kind;
                    self.queue_repair(reference, kind);
                }
            }
        } else if let Some((scrubbed, kind)) = g.scrubbing
            && scrubbed == reference
        {
            g.scrubbing = None;
            if result.is_err() {
                g.found += 1;
                self.queue_repair(reference, kind);
            }
        } else {
            let to = g
                .serving
                .iter()
                .position(|s| s.is_some_and(|(r, _)| r == reference))
                .expect("a read in flight");
            let (_, silent) = g.serving[to].take().expect("a read in flight");
            let to = u8::try_from(to).expect("a replica index");
            let mut header = self.header(Command::Block);
            header.op = reference.address.into();
            let message = match result {
                Ok(block) => self.message_with(&mut header, &block.bytes()[..BLOCK_SIZE]),
                Err(_) if silent => None,
                Err(_) => self.message_with(&mut header, &reference.checksum.to_le_bytes()),
            };
            if let Some(message) = message
                && self.view_durable()
            {
                self.send(io, to, &message);
            }
        }
    }

    /// Queues `reference` for repair, unless it is queued.
    fn queue_repair(&mut self, reference: Reference, kind: BlockType) {
        let g = &mut self.grid;
        if g.queued(reference).is_some() {
            return;
        }
        assert!(g.queue.len() < QUEUE_MAX, "room is kept for every read");
        g.queue.push_back(Damaged {
            reference,
            kind,
            missing: 0,
            installing: false,
        });
    }

    /// On each tick: the scrubber's next read, and the request_block of a
    /// peer that did not answer goes to the next one.
    pub(super) fn grid_tick<I: Io>(&mut self, io: &mut I) {
        let now = io.monotonic();
        let g = &mut self.grid;
        if g.resend.fire(now) {
            g.resend.stop();
            self.grid_silent(io);
        }
        if self.grid.scrub.fire(now) {
            self.grid.scrub.start(now);
            self.scrub(io);
        }
        self.grid_pump(io);
    }

    /// The peer asked for a block did not answer within the resend timeout.
    fn grid_silent<I: Io>(&mut self, io: &mut I) {
        let g = &mut self.grid;
        // A peer is silent, so not every peer can answer in this round:
        // its "not available" answers may come from reads that failed
        // only this once, and are asked again. So may this replica's own
        // read, as a peer that is down may never answer: the reads waiting
        // for the block read it again, or else the scrubber's slot does,
        // and either queues it again if that fails.
        if let Some((reference, _)) = g.asked.take()
            && let Some(i) = g.queued(reference)
        {
            let waiting = (g.reads.iter()).any(|r| r.reference == reference && !r.submitted);
            let Damaged {
                kind, installing, ..
            } = g.queue[i];
            if waiting && !installing {
                g.queue.remove(i);
            } else if !installing
                && g.scrubbing.is_none()
                && let Some(buffer) = self.pool.acquire()
                && g.grid.read(io, reference, kind, buffer).is_ok()
            {
                g.queue.remove(i);
                g.scrubbing = Some((reference, kind));
            } else {
                g.queue[i].missing = 0;
            }
        }
        g.attempt = g.attempt.wrapping_add(1);
        // Another block gets its turn, in case this one's peers are gone.
        g.queue.rotate_left(1.min(g.queue.len()));
    }

    /// Reads the next block of the scrubber's tour.
    fn scrub<I: Io>(&mut self, io: &mut I) {
        let g = &mut self.grid;
        // Room for every read of the caller's and the replica's own.
        if g.scrubbing.is_some() || g.queue.len() + READS_MAX + 1 >= QUEUE_MAX {
            return;
        }
        if g.position == g.count && g.tour.is_some() {
            return; // The tour ends in `tour`.
        }
        if g.position == g.count {
            g.cycles += u64::from(g.count > 0);
            g.position = 0;
            g.count = self.state_machine.blocks();
            if g.count == 0 {
                return;
            }
        }
        let index = (g.origin % g.count + g.position) % g.count;
        if index >= self.state_machine.blocks() {
            g.position = g.count; // The state dropped blocks: a new cycle.
            return;
        }
        let (reference, kind) = self.state_machine.block(index);
        if g.queued(reference).is_some() {
            g.position += 1;
            return; // Repair has it.
        }
        if g.grid.writing(reference.address) {
            return; // Read on the next interval.
        }
        let Some(buffer) = self.pool.acquire() else {
            return;
        };
        if g.grid.read(io, reference, kind, buffer).is_ok() {
            g.scrubbing = Some((reference, kind));
            g.position += 1;
        }
    }

    /// The repair task for the grid (`Class::Repair`): asks a peer for the
    /// first damaged block, unless a request is in flight. Returns whether
    /// it did anything.
    pub(super) fn grid_repair<I: Io>(&mut self, io: &mut I) -> bool {
        let n = self.replica_count();
        if self.grid.asked.is_some() || !self.view_durable() {
            return false;
        }
        let me = self.config.replica;
        let Some(i) = self.grid.queue.iter().position(|d| !d.installing) else {
            return false;
        };
        let damaged = &self.grid.queue[i];
        let start = u32::from(me) + 1 + self.grid.attempt;
        let to = (0..u32::from(n))
            .map(|k| u8::try_from((start + k) % u32::from(n)).expect("an index"))
            .find(|&to| to != me && damaged.missing & 1 << to == 0);
        let Some(to) = to else {
            self.unrepairable(i);
            return true;
        };
        let (reference, kind) = (damaged.reference, damaged.kind);
        let mut header = self.header(Command::RequestBlock);
        header.op = reference.address.into();
        // A peer that has executed fewer ops may not have written it yet.
        header.commit = self.commit_min.into();
        let body = [reference.checksum.to_le_bytes().as_slice(), &[kind as u8]].concat();
        let Some(message) = self.message_with(&mut header, &body) else {
            return false;
        };
        self.send(io, to, &message);
        self.grid.asked = Some((reference, to));
        self.grid.resend.start(io.monotonic());
        true
    }

    /// No replica holds damaged block `i` whole: every read waiting for it
    /// fails, and it leaves the queue. The scrubber finds it again. A read
    /// of it still in flight ends on its own.
    fn unrepairable(&mut self, i: usize) {
        let g = &mut self.grid;
        let reference = g.queue.remove(i).expect("queued").reference;
        g.unrepairable += 1;
        // A tour of a checkpoint goes round again; the replica's own read of
        // its root is submitted again, and repaired again.
        // shortcut: a checkpoint's blocks stay in the grid while a peer may
        // sync to it; once the forest frees them (T2.3.1), a replica that
        // finds one unrepairable asks for a newer checkpoint instead.
        if g.tour.is_some() {
            g.tour = Some(false);
        }
        let waiting = |r: &Read| r.reference == reference && !r.submitted && !r.own;
        while let Some(r) = g.reads.iter().position(waiting) {
            g.reads.swap_remove(r);
            g.done.push_back((reference, Err(GridError::Unrepairable)));
        }
    }

    /// A peer asks for a block: read it, checked, to answer with block.
    pub(super) fn on_request_block<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let (to, address) = (header.replica, header.op.get());
        let Ok(&request) = <&[u8; REQUEST]>::try_from(body) else {
            return;
        };
        let Some(kind) = block_type(request[CHECKSUM]) else {
            return;
        };
        let blocks = io.size(Zone::Grid) / BLOCK_SIZE as u64;
        let reference = Reference {
            address,
            checksum: u128::from_le_bytes(request[..CHECKSUM].try_into().expect("16 bytes")),
        };
        // Not yet executed as far as the asker, or the state machine's block
        // not yet written: this replica may still write the block, so it
        // answers only with the block, whole, never "not available". A
        // syncing replica executes nothing until its sync ends, which may
        // wait for the asker's blocks, so it answers either way.
        let executing = self.commit_min < header.commit.get() && self.sync.is_none();
        let silent = executing || self.grid.writing();
        let g = &mut self.grid;
        let idle = g.serving[usize::from(to)].is_none() && !g.grid.writing(address);
        if to == self.config.replica || !(1..=blocks).contains(&address) || !idle {
            return; // It asks again.
        }
        if let Some(buffer) = self.pool.acquire()
            && g.grid.read(io, reference, kind, buffer).is_ok()
        {
            g.serving[usize::from(to)] = Some((reference, silent));
        }
    }

    /// A peer's answer to request_block: the block, written back if it
    /// passes every check against the reference asked for, or "not
    /// available".
    pub(super) fn on_block<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let (from, address) = (header.replica, header.op.get());
        let g = &mut self.grid;
        if from == self.config.replica {
            return;
        }
        if body.len() == CHECKSUM {
            let checksum = u128::from_le_bytes(body.try_into().expect("16 bytes"));
            let reference = Reference { address, checksum };
            if let Some(i) = g.queued(reference) {
                g.queue[i].missing |= 1 << from;
            }
            if g.asked == Some((reference, from)) {
                g.asked = None; // The next peer at once.
                g.resend.stop();
            }
            return;
        }
        let wanted = g.queue.iter().position(|d| {
            !d.installing
                && d.reference.address == address
                && body.len() == BLOCK_SIZE
                && grid::verify(d.reference, d.kind, body).is_ok()
        });
        let Some(i) = wanted else {
            g.refused += 1;
            return;
        };
        let Damaged {
            reference, kind, ..
        } = g.queue[i];
        if g.asked.is_some_and(|(r, _)| r == reference) {
            g.asked = None;
            g.resend.stop();
        }
        if g.grid.busy(address) {
            return; // Asked for again.
        }
        let Some(mut buffer) = self.pool.acquire() else {
            return;
        };
        buffer.bytes_mut().expect("only handle")[..BLOCK_SIZE].copy_from_slice(body);
        if let Ok(written) = g.grid.write(io, address, kind, buffer) {
            assert_eq!(
                written, reference,
                "a block is written back only if it is the one referenced"
            );
            g.queue[i].installing = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Config;
    use granite_base::constants::FORMAT;
    use granite_base::header::{Operation, VERSION};
    use granite_io::Peer;
    use granite_io::event_loop::{Class, Tasks};
    use granite_io::memory::{Hub, Memory};
    use granite_io::message_pool::MessagePool;
    use zerocopy::{FromZeros, IntoBytes};

    const CLUSTER: u128 = 7;
    const GROUP: u32 = 3;

    struct Noop;

    impl StateMachine for Noop {
        fn execute(&mut self, _: u64, _: u64, _: Operation, _: &[u8], _: &mut [u8]) -> u32 {
            0
        }

        fn events(&self, _: Operation, _: &[u8]) -> u64 {
            1
        }
    }

    /// A data file whose grid holds 4 blocks.
    fn zones() -> [u64; 4] {
        let mut zones = granite_storage::layout::zone_sizes(FORMAT.grid_growth_step);
        zones[Zone::Grid as usize] = 4 * FORMAT.grid_block_size;
        zones
    }

    fn drain(io: &mut Memory, r: &mut Replica<'_, Noop>) {
        while let Some(completion) = io.poll() {
            r.complete(io, completion);
        }
    }

    /// A block sealed for `address` as the grid seals it, with content
    /// `fill`, and its reference.
    fn block(address: u64, fill: u8) -> (Vec<u8>, Reference) {
        let mut bytes = vec![fill; BLOCK_SIZE];
        bytes[16..24].copy_from_slice(&address.to_le_bytes());
        bytes[24] = BlockType::PartData as u8;
        bytes[25..HEADER_SIZE].fill(0);
        let sum = checksum(&bytes[16..]);
        bytes[..16].copy_from_slice(&sum.to_le_bytes());
        let reference = Reference {
            address,
            checksum: sum,
        };
        assert_eq!(grid::verify(reference, BlockType::PartData, &bytes), Ok(()));
        (bytes, reference)
    }

    /// A block message from replica `from` for `address`, with `body`.
    fn answer(from: u8, address: u64, body: &[u8]) -> Vec<u8> {
        let mut header = Header::new_zeroed();
        header.cluster = CLUSTER.into();
        header.group = GROUP.into();
        header.replica = from;
        header.command = Command::Block as u8;
        header.version = VERSION;
        header.op = address.into();
        header.seal(body);
        [header.as_bytes(), body].concat()
    }

    /// The bytes block `address` holds on the disk of `io`.
    fn stored(io: &mut Memory, pool: &MessagePool, address: u64) -> Vec<u8> {
        use granite_io::Storage;
        let offset = (address - 1) * BLOCK_SIZE as u64;
        let buffer = pool.acquire().unwrap();
        io.read(1, Zone::Grid, offset, BLOCK_SIZE as u32, buffer)
            .unwrap();
        loop {
            if let Some(granite_io::Completion::Read { tag: 1, buffer, .. }) = io.poll() {
                return buffer.bytes()[..BLOCK_SIZE].to_vec();
            }
        }
    }

    /// Gate of T2.2.6: a block a peer offers is written back only if it is
    /// the one the damaged read referenced. A block of another checksum at
    /// the same address is refused, and the read waits on; the right one is
    /// written back, and the read submitted again finds it.
    #[test]
    fn a_wrong_block_from_a_peer_is_refused_and_the_right_one_repairs() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        // Block 2 was never written here: its read fails and waits.
        let (right, reference) = block(2, 0xa5);
        r.read_block(&mut io, reference, BlockType::PartData)
            .unwrap();
        drain(&mut io, &mut r);
        assert!(r.take_read().is_none(), "the read waits for repair");
        assert!(r.run(&mut io, Class::Repair), "request_block goes out");
        assert_eq!(r.grid.asked, Some((reference, 1)));
        let (wrong, _) = block(2, 0x5a);
        r.receive(&mut io, &answer(1, 2, &wrong));
        drain(&mut io, &mut r);
        assert_eq!((r.grid_refused(), r.grid_repaired()), (1, 0));
        assert_ne!(stored(&mut io, &pool, 2), wrong, "never written back");
        assert!(r.take_read().is_none(), "still waiting");
        r.receive(&mut io, &answer(1, 2, &right));
        drain(&mut io, &mut r);
        assert_eq!((r.grid_refused(), r.grid_repaired()), (1, 1));
        let (got, result) = r.take_read().expect("the read is submitted again");
        assert_eq!(got, reference);
        assert_eq!(&result.unwrap().bytes()[..BLOCK_SIZE], right.as_slice());
    }

    /// Gate of T2.2.6: when every other replica answers that it does not
    /// hold the block, the read fails with a typed error and the replica
    /// counts the block as unrepairable.
    #[test]
    fn a_block_no_peer_holds_fails_the_read_with_a_typed_error() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let (_, reference) = block(3, 1);
        r.read_block(&mut io, reference, BlockType::PartData)
            .unwrap();
        drain(&mut io, &mut r);
        for from in [1, 2] {
            assert!(r.run(&mut io, Class::Repair));
            assert_eq!(r.grid.asked, Some((reference, from)));
            r.receive(&mut io, &answer(from, 3, &reference.checksum.to_le_bytes()));
            drain(&mut io, &mut r);
        }
        assert!(r.take_read().is_none());
        assert!(r.run(&mut io, Class::Repair), "no peer is left to ask");
        assert!(matches!(
            r.take_read(),
            Some((got, Err(GridError::Unrepairable))) if got == reference
        ));
        assert_eq!(r.grid_unrepairable(), 1);
        assert!(r.grid.queue.is_empty());
    }

    fn replica<'a>(io: &mut Memory, pool: &'a MessagePool, count: u8) -> Replica<'a, Noop> {
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: (0..u64::from(count)).map(Peer).collect(),
        };
        let mut r = Replica::new(io, config, Noop, pool);
        drain(io, &mut r);
        r
    }

    /// Two reads of one block in flight: the first fails and waits for
    /// repair, the peers say they do not hold it, and only the waiting read
    /// fails; the other ends on its own and queues the block again.
    #[test]
    fn a_read_in_flight_outlives_the_unrepairable_verdict() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool, 3);
        let (_, reference) = block(3, 1);
        for _ in 0..2 {
            r.read_block(&mut io, reference, BlockType::PartData)
                .unwrap();
        }
        let first = io.poll().expect("the first read");
        r.complete(&mut io, first);
        for from in [1, 2] {
            assert!(r.run(&mut io, Class::Repair));
            r.receive(&mut io, &answer(from, 3, &reference.checksum.to_le_bytes()));
        }
        assert!(r.run(&mut io, Class::Repair));
        assert!(matches!(
            r.take_read(),
            Some((_, Err(GridError::Unrepairable)))
        ));
        drain(&mut io, &mut r);
        assert!(r.take_read().is_none(), "the second read waits for repair");
        assert_eq!(r.grid.queue.len(), 1);
    }

    /// Writes `bytes` as block `address` straight to the disk of `io`.
    fn put(io: &mut Memory, pool: &MessagePool, address: u64, bytes: &[u8]) {
        use granite_io::Storage;
        let mut buffer = pool.acquire().unwrap();
        buffer.bytes_mut().unwrap()[..BLOCK_SIZE].copy_from_slice(bytes);
        let offset = (address - 1) * BLOCK_SIZE as u64;
        io.write(2, Zone::Grid, offset, BLOCK_SIZE as u32, buffer)
            .unwrap();
        while !matches!(
            io.poll(),
            Some(granite_io::Completion::Write { tag: 2, .. })
        ) {}
    }

    /// A read that failed once waits for repair; the peer asked is down for
    /// good and never answers. When the request times out, the read reads
    /// the replica's own copy again, which is whole now, and finishes,
    /// rather than wait on peers forever.
    #[test]
    fn a_read_that_failed_once_reads_its_own_copy_again_when_a_peer_is_silent() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool, 3);
        let (bytes, reference) = block(2, 0xa5);
        r.read_block(&mut io, reference, BlockType::PartData)
            .unwrap();
        drain(&mut io, &mut r);
        assert!(r.take_read().is_none(), "the read failed and waits");
        assert!(r.run(&mut io, Class::Repair));
        assert_eq!(r.grid.asked, Some((reference, 1)), "replica 1 is down");
        put(&mut io, &pool, 2, &bytes);
        // The clocks of `Memory` stand still: the request times out here.
        r.grid_silent(&mut io);
        r.grid_pump(&mut io);
        drain(&mut io, &mut r);
        let (got, result) = r.take_read().expect("the read finished");
        assert_eq!(got, reference);
        assert_eq!(&result.unwrap().bytes()[..BLOCK_SIZE], bytes.as_slice());
        assert!(r.grid.queue.is_empty());
    }

    /// During the tour of a checkpoint the replica loads, the scrubber found
    /// a block damaged once; no read waits on it, and the peer asked is down
    /// for good. When the request times out, the replica reads its own copy
    /// again, whole now, drops the block from repair, and the tour, and so
    /// the sync, ends, rather than wait for a peer's scrubber.
    #[test]
    fn a_block_the_scrubber_found_is_read_again_when_a_peer_is_silent() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool, 3);
        r.sync = Some(super::super::Sync::Fetching);
        r.grid.tour = Some(true);
        let (bytes, reference) = block(2, 0xa5);
        r.queue_repair(reference, BlockType::PartData); // As the scrubber does.
        assert!(r.run(&mut io, Class::Repair));
        assert_eq!(r.grid.asked, Some((reference, 1)), "replica 1 is down");
        put(&mut io, &pool, 2, &bytes);
        r.grid_silent(&mut io); // The request times out.
        drain(&mut io, &mut r);
        r.grid_pump(&mut io);
        assert!(r.grid.queue.is_empty() && r.grid.scrubbing.is_none());
        assert!(r.grid.tour.is_none() && r.sync.is_none(), "the sync ended");
    }

    /// A fetching replica has still to fetch a block before the root is
    /// read and while repair has it; once the tour went past a block it
    /// holds, it no longer does, nor does a replica not fetching.
    #[test]
    fn a_block_is_unfetched_only_while_the_sync_still_has_to_fetch_it() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool, 3);
        let (_, reference) = block(2, 0xa5);
        assert!(!r.unfetched(reference), "not fetching");
        r.sync = Some(super::super::Sync::Fetching);
        assert!(r.unfetched(reference), "the root is not read yet");
        r.grid.tour = Some(true);
        assert!(!r.unfetched(reference), "the state does not name it");
        r.queue_repair(reference, BlockType::PartData);
        assert!(r.unfetched(reference), "repair has it");
    }

    /// A group of one has no peer to repair from: the read fails at once.
    #[test]
    fn a_lone_replica_fails_a_damaged_read() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool, 1);
        let (_, reference) = block(2, 1);
        r.read_block(&mut io, reference, BlockType::PartData)
            .unwrap();
        drain(&mut io, &mut r);
        assert!(r.run(&mut io, Class::Repair));
        assert!(matches!(
            r.take_read(),
            Some((_, Err(GridError::Unrepairable)))
        ));
    }

    /// A replica that has executed fewer ops than the asker may not have
    /// written the block yet: it never says "not available" for a block it
    /// is about to hold, but it answers with one it holds whole, so that a
    /// replica that cannot catch up still gives what it has.
    #[test]
    fn a_replica_behind_the_asker_answers_only_with_the_block() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool, 3);
        let (bytes, reference) = block(2, 1);
        let body = [
            reference.checksum.to_le_bytes().as_slice(),
            &[BlockType::PartData as u8],
        ]
        .concat();
        let ask = |r: &mut Replica<'_, Noop>, io: &mut Memory, commit: u64| {
            let mut header = Header::new_zeroed();
            header.cluster = CLUSTER.into();
            header.group = GROUP.into();
            header.replica = 1;
            header.command = Command::RequestBlock as u8;
            header.version = VERSION;
            header.op = 2u64.into();
            header.commit = commit.into();
            header.seal(&body);
            r.receive(io, &[header.as_bytes(), &body].concat());
            assert!(
                r.grid.serving[1].is_some(),
                "commit {commit}: it reads the block"
            );
            drain(io, r);
            r.sent(Command::Block)
        };
        // Not held: behind, it stays silent; level, it says "not available".
        assert_eq!(ask(&mut r, &mut io, 1), 0);
        assert_eq!(ask(&mut r, &mut io, 0), 1);
        // Held whole: behind, it answers with the block.
        put(&mut io, &pool, 2, &bytes);
        assert_eq!(ask(&mut r, &mut io, 1), 2);
    }

    /// The caller's reads are bounded: one past [`READS_MAX`] is refused.
    #[test]
    fn reads_past_the_bound_are_refused() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let (_, reference) = block(1, 1);
        for _ in 0..READS_MAX {
            r.read_block(&mut io, reference, BlockType::PartData)
                .unwrap();
        }
        assert_eq!(
            r.read_block(&mut io, reference, BlockType::PartData),
            Err(Busy)
        );
    }

    /// Gate of T2.2.6, by calculation: the default pace scrubs a 1 TiB grid
    /// in under a day.
    #[test]
    fn a_full_scrub_of_a_tebibyte_takes_under_a_day() {
        let blocks = (1u64 << 40) / BLOCK_SIZE as u64;
        let seconds = blocks * SCRUB_INTERVAL / 1_000_000_000;
        assert_eq!((blocks, seconds), (8_388_608, 83_886));
        assert!(seconds < 24 * 3600);
    }

    /// A state naming the blocks `0`, for the scrubber's tour.
    struct Named(Vec<Reference>);

    impl StateMachine for Named {
        fn execute(&mut self, _: u64, _: u64, _: Operation, _: &[u8], _: &mut [u8]) -> u32 {
            0
        }

        fn events(&self, _: Operation, _: &[u8]) -> u64 {
            1
        }

        fn blocks(&self) -> u64 {
            self.0.len() as u64
        }

        fn block(&self, index: u64) -> (Reference, BlockType) {
            (self.0[index as usize], BlockType::PartData)
        }
    }

    /// A fetching replica has still to fetch each block its tour has not
    /// reached in this pass, and no longer one the tour went past: a block
    /// passed with bytes no fault explains stays the checker's to report.
    #[test]
    fn a_block_the_tour_went_past_is_no_longer_unfetched() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: (0..3).map(Peer).collect(),
        };
        let blocks: Vec<_> = (1..=4).map(|address| block(address, 1).1).collect();
        let mut r = Replica::new(&mut io, config, Named(blocks.clone()), &pool);
        while let Some(completion) = io.poll() {
            r.complete(&mut io, completion);
        }
        r.sync = Some(super::super::Sync::Fetching);
        (r.grid.tour, r.grid.count) = (Some(true), 4);
        let first = r.grid.origin % 4;
        for position in 0..=4 {
            r.grid.position = position;
            for (i, &reference) in blocks.iter().enumerate() {
                // The tour reads index (origin + p) mod count at its p-th step.
                let passed = (0..position).any(|p| (first + p) % 4 == i as u64);
                assert_eq!(
                    r.unfetched(reference),
                    !passed,
                    "block {i}, position {position}"
                );
            }
        }
    }
}
