//! State sync (document 02 section 5, State sync).
//!
//! A replica that lags further than its peers' WALs reach cannot catch up
//! by repairing its log: it learns so when the primary's commit is more
//! than a WAL's worth of ops past its log, or when every other replica
//! answers that what repair asks for is outside its WAL. It then asks every
//! peer for its latest durable checkpoint with request_sync_checkpoint, and
//! each peer in status normal that is not syncing itself answers with
//! sync_checkpoint: the checkpoint op's prepare header and where the state
//! lies in the grid.
//!
//! The replica adopts a checkpoint only once a replication quorum of peers
//! named the same one (an assertion at the superblock update): one peer
//! alone may be corrupt. It must lie past every op the replica may have
//! acknowledged, which it then no longer holds; a checkpoint is of
//! committed ops, so those were either in it or never committed. The
//! superblock update that names the checkpoint is the commit point, after
//! which the old state is gone: a crash before it restarts the sync, one
//! after it resumes.
//!
//! The log then goes on from the checkpoint op, whose header the
//! superblock keeps, and repair brings the ops after it. The state is
//! loaded from the checkpoint's root block, read, and repaired from a peer
//! where missing; then every block the state names is read in turn and
//! repaired where missing, as fast as reads and repair go (the `grid`
//! module). Until then the replica executes nothing, serves no reads and
//! takes no further checkpoint, and it acknowledges only the prepares after
//! the checkpoint that its WAL holds durably.

use granite_base::header::{Command, Header};
use granite_io::Io;
use granite_storage::grid::Reference;
use granite_storage::superblock;
use zerocopy::IntoBytes;

use super::{CHECKSUM, HEADER, Replica, SLOTS, SYNC_BODY, Status, Sync, Target};
use crate::state_machine::StateMachine;

/// Bytes of a reference in a sync_checkpoint body.
const REFERENCE: usize = 8 + CHECKSUM;

impl<S: StateMachine> Replica<'_, S> {
    /// The primary's log reaches op `op`, its commit or its head: past a
    /// WAL's worth of ops after this replica's log, the op after the log is
    /// outside the primary's WAL, and the replica syncs. A quorum that names
    /// a checkpoint no further than its log ends the sync again.
    pub(super) fn lags(&mut self, op: u64) {
        if op > self.op + SLOTS {
            self.start_sync();
        }
    }

    /// Starts asking the peers for their latest checkpoint, unless syncing
    /// already. A primary, or a new primary in its view change, never starts
    /// a sync, nor adopts a checkpoint in one begun before ([`Self::leads`]).
    pub(super) fn start_sync(&mut self) {
        let status = matches!(
            self.status,
            Status::Normal | Status::ViewChange | Status::RecoveringHead
        );
        if self.sync.is_some() || !status || self.leads() {
            return;
        }
        self.sync = Some(Sync::Asking);
        self.answers.fill(None);
        self.unavailable_peers = 0;
        self.progress(); // Asked at once.
    }

    /// A peer that syncs asks for this replica's latest durable checkpoint.
    /// A replica that is syncing itself does not hold its own whole.
    pub(super) fn on_request_sync_checkpoint<I: Io>(&mut self, io: &mut I, header: &Header) {
        let to = header.replica;
        if to == self.config.replica || self.sync.is_some() || !self.view_durable() {
            return;
        }
        let Some((checkpoint, roots)) = self.checkpoint() else {
            return; // None yet.
        };
        let mut body = [0; SYNC_BODY];
        body[..HEADER].copy_from_slice(checkpoint.as_bytes());
        let references = [roots.manifest, roots.free_set, roots.client_sessions];
        for (i, reference) in references.into_iter().enumerate() {
            let at = HEADER + i * REFERENCE;
            body[at..at + 8].copy_from_slice(&reference.address.to_le_bytes());
            body[at + 8..at + REFERENCE].copy_from_slice(&reference.checksum.to_le_bytes());
        }
        let mut reply = self.header(Command::SyncCheckpoint);
        reply.op = checkpoint.op;
        if let Some(message) = self.message_with(&mut reply, &body) {
            self.send(io, to, &message);
        }
    }

    /// A peer names its latest checkpoint. Once a replication quorum of
    /// peers named the same one, past every op this replica may have
    /// acknowledged, it adopts it; a quorum that names one no further than
    /// its log means repair can go on from the log after all.
    pub(super) fn on_sync_checkpoint<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let from = header.replica;
        let Some(target) = target(header, body) else {
            return; // Not an answer this replica takes.
        };
        let quorum = self.quorum();
        let me = self.config.replica;
        if !matches!(self.sync, Some(Sync::Asking)) || from == me {
            return;
        }
        self.answers[usize::from(from)] = Some(target);
        let named = (self.answers.iter().enumerate())
            .filter(|(_, answer)| **answer == Some(target))
            .fold(0u64, |bits, (r, _)| bits | 1 << r);
        if named.count_ones() < quorum {
            return;
        }
        if target.header.op.get() <= self.held() {
            self.sync = None;
            self.unavailable_peers = 0;
            return self.execute(io);
        }
        if self.leads() {
            return; // It goes on asking, and adopts as a backup.
        }
        self.sync = Some(Sync::Adopting(named));
        self.adopt_checkpoint(io);
    }

    /// Makes the checkpoint a quorum named durable in the superblock, once
    /// nothing of the old state is in flight: no superblock update, no
    /// checkpoint of its own, no block the state machine writes, no read of
    /// the caller's and nothing in the WAL.
    pub(super) fn adopt_checkpoint<I: Io>(&mut self, io: &mut I) {
        let Some(Sync::Adopting(named)) = self.sync else {
            return;
        };
        let target = self.answers[named.trailing_zeros() as usize].expect("named");
        let busy = self.persisting || self.checkpointing.is_some();
        if busy || !self.grid.idle() || !self.wal.idle() || self.leads() {
            return; // Retried on the next completion or tick.
        }
        assert!(
            named.count_ones() >= self.quorum() && named & 1 << self.config.replica == 0,
            "a checkpoint that a replication quorum of peers did not name is never adopted"
        );
        let op = target.header.op.get();
        assert!(
            op > self.held(),
            "a sync adopts a checkpoint past every op the replica may have acknowledged"
        );
        let checksum = target.header.checksum.get();
        let mut record = self.superblock.record().expect("open").clone();
        record.sequence += 1;
        // The installed headers past the checkpoint stay if they go on from
        // it, for a restart to find.
        record
            .vsr
            .headers
            .retain(|h| Header::decode(h).expect("written").op.get() > op);
        let first = record
            .vsr
            .headers
            .first()
            .map(|h| *Header::decode(h).expect("written"));
        if first.is_some_and(|h| h.op.get() == op + 1 && h.parent.get() != checksum) {
            record.vsr.headers.clear();
        }
        record.vsr.commit_op = op;
        record.vsr.checkpoint_op = op;
        let header = target.header.as_bytes().try_into().expect("a header");
        record.vsr.checkpoint_header = Some(header);
        record.checkpoint = target.roots;
        self.superblock.update(io, record);
        self.persisting = true;
    }

    /// Whether the replica is the primary of its view, or the new primary of
    /// its view change: it adopts no checkpoint then, as a view change whose
    /// new primary lags gives way to the next view, where it is a backup.
    fn leads(&self) -> bool {
        self.primary() == self.config.replica
            && matches!(self.status, Status::Normal | Status::ViewChange)
    }

    /// The highest op the replica may have acknowledged, or holds.
    fn held(&self) -> u64 {
        self.op.max(self.written).max(self.acknowledged)
    }

    /// The checkpoint `target` is durable: the log goes on from its op, and
    /// the state is loaded from its root block.
    pub(super) fn adopted<I: Io>(&mut self, io: &mut I, target: Target) {
        let header = target.header;
        let (op, checksum) = (header.op.get(), header.checksum.get());
        self.adopted += 1;
        self.pipeline.clear();
        self.loaded = None;
        self.faulty.fill(false);
        self.faulty_count = 0;
        (self.op, self.appended, self.durable, self.commit_min) = (op, op, op, op);
        self.commit_max = self.commit_max.max(op);
        self.written = 0;
        self.parent = checksum;
        let next = header.timestamp.get() + u64::from(header.size.get());
        self.timestamp = self.timestamp.max(next);
        self.executed_timestamp = header.timestamp.get() + 1;
        (self.log_start, self.start_header, self.checkpoint_op) = (op, Some(header), op);
        // The primary's headers past the checkpoint stay if they go on from
        // it; repair fills any gap before them.
        while self.log_headers.front().is_some_and(|h| h.op.get() <= op) {
            self.log_headers.pop_front();
        }
        // A start_view taken before ends before the checkpoint: the
        // primary's log has gone past it, and is asked for again.
        if self.target.last().is_some_and(|h| h.op.get() < op) {
            self.target.clear();
            self.target_key = None;
            self.start_view = None;
        }
        if (self.log_headers.front())
            .is_some_and(|h| h.op.get() == op + 1 && h.parent.get() != checksum)
        {
            self.log_headers.clear();
        }
        self.stale = self.status == Status::Normal;
        self.wal.reset(op, checksum);
        self.wal.checkpointed(op);
        self.sync = Some(Sync::Fetching);
        self.unavailable_peers = 0;
        self.progress();
        self.fetch(io, target.roots.manifest);
    }

    /// Every block of the checkpoint is held: the replica executes again.
    pub(super) fn synced<I: Io>(&mut self, io: &mut I) {
        assert!(matches!(self.sync, Some(Sync::Fetching)));
        self.sync = None;
        self.syncs += 1;
        self.execute(io);
    }
}

/// The checkpoint a sync_checkpoint names, if its body is one.
fn target(header: &Header, body: &[u8]) -> Option<Target> {
    if body.len() != SYNC_BODY {
        return None;
    }
    let checkpoint = *Header::decode(&body[..HEADER]).ok()?;
    let op = checkpoint.op.get();
    if checkpoint.command() != Some(Command::Prepare) || op == 0 || op != header.op.get() {
        return None;
    }
    let reference = |i: usize| {
        let at = HEADER + i * REFERENCE;
        Reference {
            address: u64::from_le_bytes(body[at..at + 8].try_into().expect("8 bytes")),
            checksum: u128::from_le_bytes(body[at + 8..at + REFERENCE].try_into().expect("16")),
        }
    };
    Some(Target {
        header: checkpoint,
        roots: superblock::Checkpoint {
            manifest: reference(0),
            free_set: reference(1),
            client_sessions: reference(2),
        },
    })
}
