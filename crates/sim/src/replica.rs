//! `granite_vsr` replicas under the simulator: one group, each replica
//! driven by its own shard event loop on a simulated node whose data file is
//! formatted first, with a state machine that records what it executes. A
//! load generator hands bursts of requests straight to the primary of the
//! latest view in status normal, retrying those refused as busy, until
//! [`REQUESTS`] are taken, or [`FAULT_REQUESTS`] spread over the fault phase
//! of a run with network or crash faults.
//!
//! A run with network, crash or WAL faults injects them for [`FAULT_TIME`],
//! then stops them, heals any partition, and runs on with none until
//! [`FAULT_DURATION`]. WAL faults (bit flips, lost and misdirected writes,
//! misdirected and failed reads, torn writes at a crash) hit only the WAL
//! zones, within the bound of crate::storage.
//!
//! Checked on every run:
//! - Each replica executes ops exactly once and in op order (an assertion
//!   in [`Recorder`]), and the ops every two replicas executed agree: one
//!   replica's list is a prefix of the other's (invariants 1 and 3, the log
//!   part).
//! - No replica truncates a committed op: every op a replica drops from its
//!   log, or from the log it installs, is compared with the ops executed by
//!   any replica so far, which include every op acknowledged to a client
//!   (the primary replies only to what it executes), in the replica's view
//!   or an earlier one. A primary of an old view that installs its log after
//!   a later view started may drop an op that the later view committed: its
//!   own view can commit nothing more (invariant 2, as `models/vsr` states
//!   it).
//! - A primary that starts its view, and at the end the primary of the
//!   latest view in status normal, holds every op executed by any replica
//!   in its view or an earlier one (invariant 2).
//! - A replica that crashes stays down. Its WAL is then recovered from its
//!   disk, and must hold every op the replica acknowledged with prepare_ok
//!   or counted as its own durable write (invariant 6), unless its header
//!   ring suffered a write fault, which recovery (T2.2.5) handles. Its
//!   superblock,
//!   opened from the disk, must hold a view and a log_view at least as high
//!   as any message it sent stood on.
//! - After the faults stop, a group with a view-change quorum alive has,
//!   within [`RECOVERY`], a primary in status normal with a view-change
//!   quorum in status normal in its view, and within [`COMPLETE`] every live
//!   replica's log complete and identical: status normal in one view, the
//!   same head op and checksum, every op held and executed, and no slot
//!   known damaged.
//!
//! - Invariant 5: each replica executes ops whose timestamps leave room for
//!   their events, one each, before the next op's (an assertion in
//!   [`Recorder`], as in the replica).
//!
//! With [`Faults::grid`] the state machines also write grid blocks, the
//! driver reads them, and storage faults hit the grid instead of the WAL;
//! crate::grid_repair has the checks.
//!
//! Clock faults ([`ClockFaults`]) skew the wall clocks of some nodes from
//! the start, make them drift, and step them either way during the fault
//! phase; at its end each clock steps back to its first offset. Every run
//! measures how far each timestamp a primary assigns is from true time
//! ([`Outcome::timestamp_error`]).
//!
//! A run may also have one replica alone faulty for a window ([`Lone`]):
//! slow, paused, partitioned one way or both, or crashed for good. A paused
//! or busy process does not run, its timeouts included. crate::failover
//! checks invariants 8 and 9 with these.
//!
//! With no fault, also: every replica executes every request, stays in
//! status normal, and hears the primary often enough that no suspicion
//! timeout fires. Every deadline a timeout is armed with, and every
//! firing, is folded into [`Outcome::firings`], which two runs of a seed
//! compare.

use std::collections::BTreeMap;

use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header, Operation, VERSION};
use granite_io::conformance::seal;
use granite_io::event_loop::EventLoop;
use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_io::{CONNECT_TIMEOUT, Peer, Storage, Zone};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};
use granite_storage::layout::zone_sizes;
use granite_storage::superblock::{self, Identity, OpenError, Superblock};
use granite_storage::wal::recovery::Recovery;
use granite_vsr::{Config, GridError, Replica, StateMachine, Status};
use zerocopy::IntoBytes;

use crate::network::{self, Fabric, Latency, Nic};
use crate::node;
use crate::node::Skew;
use crate::runner::{Event as LogEvent, Failure, HANG, Log, Scenario};
use crate::scheduler::REALTIME_START;
use crate::storage::{self, Disk, FaultKind, Group};
use crate::{Node, Scheduler};

// The group's environment, shared with crate::clients, which drives the
// same group.
pub const MILLISECOND: u64 = 1_000_000;
pub const TICK: u64 = MILLISECOND;
/// Virtual time each group runs: a hundred heartbeats, and more than ten
/// suspicion timeouts.
pub(crate) const DURATION: u64 = 1_000 * MILLISECOND;
/// Virtual time a run with network or crash faults injects them.
pub const FAULT_TIME: u64 = 1_000 * MILLISECOND;
/// Longest virtual time, after the faults stop, for a group with a
/// view-change quorum alive to have a primary in status normal with a
/// view-change quorum in its view: a connect begun across a partition may
/// wait for [`CONNECT_TIMEOUT`], then come the longest backoff of a
/// suspicion timeout and a view change for each view whose primary is down
/// or lags.
pub const RECOVERY: u64 = CONNECT_TIMEOUT + 1_500 * MILLISECOND;
/// Longest virtual time, after the faults stop, for every live replica's
/// log to be complete and identical, when a view-change quorum is alive:
/// [`RECOVERY`], then repair of what each replica lacks.
pub const COMPLETE: u64 = RECOVERY + 400 * MILLISECOND;
/// Virtual time a run with network or crash faults runs in all.
pub const FAULT_DURATION: u64 = FAULT_TIME + RECOVERY + 500 * MILLISECOND;
/// Longest virtual time a crashed replica stays down in the fault phase.
pub const RESTART_DELAY: u64 = 100 * MILLISECOND;
/// Requests in a run with network or crash faults, a burst on one tick in
/// `FAULT_BURST_EVERY`, so that view changes find prepares in flight.
pub const FAULT_REQUESTS: u64 = 800;
const FAULT_BURST_EVERY: u64 = 8;
/// Nanoseconds per event-loop iteration, by class; 1 ms in all.
pub(crate) const BUDGETS: [u64; 6] = [400_000, 200_000, 100_000, 100_000, 150_000, 50_000];
pub(crate) const COMPLETIONS: u32 = 16;
pub(crate) const NIC_CAPACITY: u32 = 64;
pub(crate) const DISK_CAPACITY: usize = 16;
/// Requests the load generator hands the primary in a run.
pub const REQUESTS: u64 = 200;
/// Most requests in one burst: more than the pipeline and the queue hold.
const BURST_MAX: u64 = 24;
const LARGEST_BODY: u64 = 64;
/// Most buffers a group of 5 with a full pipeline was seen to hold at once:
/// posted receives, WAL header buffers, the prepares each replica holds,
/// queued requests, and acknowledgements in flight.
const POOL_PEAK: u32 = 127;
/// Buffers of the scenario's pool: twice the peak, rounded up.
pub const POOL: u32 = 2 * (POOL_PEAK + 1);

/// With [`Faults::grid`]: an op in this many writes a grid block, the
/// next block of the grid.
pub const BLOCK_EVERY: u64 = 16;
/// Blocks in the grid with [`Faults::grid`]: room for every block of
/// [`FAULT_REQUESTS`] ops.
pub const GRID_BLOCKS: u64 = 64;
const _: () = assert!(FAULT_REQUESTS / BLOCK_EVERY <= GRID_BLOCKS);
/// Reads the driver keeps outstanding at each replica, and how long before
/// the end of a run it stops issuing them, so that the last ones finish.
const DRIVER_READS: usize = 2;
const READS_STOP: u64 = 300 * MILLISECOND;

/// No storage fault.
const NO_STORAGE: storage::Faults = storage::Faults {
    torn_writes: false,
    bit_flip: 0,
    misdirected_write: 0,
    lost_write: 0,
    misdirected_read: 0,
    read_error: 0,
    latency: 0,
    latency_max: 0,
};

/// The clock faults of a run: the skews of some nodes' wall clocks.
#[derive(Clone, Copy, Debug, Default)]
pub struct ClockFaults {
    /// The nodes, a bit each, whose wall clocks are skewed.
    pub nodes: u8,
    /// Each one's first offset from true time, drawn from this range of
    /// nanoseconds.
    pub offset: (i64, i64),
    /// Each one's drift, drawn from this many nanoseconds per second either
    /// way.
    pub drift: i64,
    /// Chance per tick of the fault phase, in millionths, that a skewed
    /// clock steps, by up to `step_max` nanoseconds either way.
    pub step: u32,
    pub step_max: i64,
}

/// A fault of one replica alone, for a window of a run: the faults of
/// invariants 8 and 9 of document 02.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LoneFault {
    /// The process is busy this many nanoseconds after each completion.
    Slow(u64),
    /// The process stops, its memory kept.
    Pause,
    /// Messages to the replica (`inbound`), from it (`outbound`), or both
    /// are lost.
    Partition { inbound: bool, outbound: bool },
    /// The process crashes and stays down.
    Crash,
}

#[derive(Clone, Copy, Debug)]
pub struct Lone {
    pub replica: usize,
    pub fault: LoneFault,
    /// When the fault starts and how long it lasts, in whole ticks; a crash
    /// lasts to the end.
    pub at: u64,
    pub length: u64,
}

/// What a run injects.
#[derive(Clone, Copy, Debug, Default)]
pub struct Faults {
    pub network: network::Faults,
    /// Faults of the WAL zones of each replica's disk, within the bound of
    /// crate::storage.
    pub storage: storage::Faults,
    /// Chance, in millionths, that a node crashes at an I/O boundary.
    pub crash: u32,
    /// Replicas, a bit each, whose process never runs: they receive and
    /// send nothing, as if partitioned from the start.
    pub cut_off: u8,
    pub clock: ClockFaults,
    /// A fault of one replica, apart from the fault phase.
    pub lone: Option<Lone>,
    /// The state machines write grid blocks, which the driver reads and the
    /// scrubber checks, and the storage faults hit the grid instead of the
    /// WAL.
    pub grid: bool,
    /// A crashed replica restarts from its disk, after up to
    /// [`RESTART_DELAY`] in the fault phase and at once when it ends; one
    /// whose WAL lost an op it acknowledged with its head certain, the
    /// known limit of local recovery (document 01, WAL recovery), stays
    /// down. A replica of [`Lone`] stays down too.
    pub restart: bool,
    /// Chance, in millionths, that a crash of the run's one damaged replica
    /// (drawn from the seed) also damages its WAL's head, outside the
    /// faults' bound: the header ring's entry of its last op, which makes
    /// the head uncertain, or that op's prepare, which leaves it certain.
    pub head_damage: u32,
    /// When every replica crashes at once, if ever.
    pub crash_all: Option<u64>,
    /// With [`Faults::grid`]: the storage faults hit the WAL zones too.
    pub grid_and_wal: bool,
    /// Not a fault: the primary replicates directly to every backup instead
    /// of by the ring (`Replica::set_ring`).
    pub direct: bool,
}

impl Faults {
    pub const NONE: Faults = Faults {
        network: network::Faults {
            reset: 0,
            drop: 0,
            delay: 0,
            delay_max: 0,
            duplicate: 0,
            reorder: 0,
            symmetric_partition: 0,
            asymmetric_partition: 0,
            heal: 0,
        },
        storage: NO_STORAGE,
        crash: 0,
        cut_off: 0,
        clock: ClockFaults {
            nodes: 0,
            offset: (0, 0),
            drift: 0,
            step: 0,
            step_max: 0,
        },
        lone: None,
        grid: false,
        restart: false,
        head_damage: 0,
        crash_all: None,
        grid_and_wal: false,
        direct: false,
    };

    /// Message drop, delay, reordering and duplication.
    pub const MESSAGES: Faults = Faults {
        network: network::Faults {
            reset: 0,
            drop: 20_000,
            delay: 50_000,
            delay_max: 5 * MILLISECOND,
            duplicate: 20_000,
            reorder: 20_000,
            symmetric_partition: 0,
            asymmetric_partition: 0,
            heal: 0,
        },
        ..Faults::NONE
    };

    /// Process crashes at I/O boundaries, and nothing else.
    pub const CRASHES: Faults = Faults {
        crash: 300,
        restart: true,
        ..Faults::NONE
    };

    /// Message faults, connection resets, symmetric and asymmetric
    /// partitions, and process crashes.
    pub const NETWORK_CRASHES: Faults = Faults {
        network: network::Faults {
            reset: 1_000,
            symmetric_partition: 2_000,
            asymmetric_partition: 2_000,
            heal: 5_000,
            ..Faults::MESSAGES.network
        },
        // Lower than CRASHES: these runs are five times as long, and most
        // should keep a view-change quorum for the recovery check.
        crash: 60,
        restart: true,
        ..Faults::NONE
    };

    /// The faults of [`Faults::NETWORK_CRASHES`], and faults of the WAL:
    /// bit flips, lost and misdirected writes, misdirected and failed
    /// reads, and torn writes at a crash.
    pub const WAL_NETWORK_CRASHES: Faults = Faults {
        storage: storage::Faults {
            torn_writes: true,
            bit_flip: 1_000,
            misdirected_write: 1_000,
            lost_write: 1_000,
            misdirected_read: 2_000,
            read_error: 2_000,
            ..NO_STORAGE
        },
        ..Faults::NETWORK_CRASHES
    };

    /// Whether the run injects network, crash, storage or clock faults, and
    /// so has a fault phase and a quiet one.
    pub fn active(&self) -> bool {
        let n = self.network;
        let message = n.reset | n.drop | n.delay | n.duplicate | n.reorder;
        let clock = u32::from(self.clock.nodes);
        let all = u32::from(self.crash_all.is_some());
        message
            | n.symmetric_partition
            | n.asymmetric_partition
            | self.crash
            | self.wal()
            | clock
            | all
            != 0
    }

    /// The chances of the WAL's storage faults, or'ed.
    fn wal(&self) -> u32 {
        let s = self.storage;
        s.bit_flip
            | s.misdirected_write
            | s.lost_write
            | s.misdirected_read
            | s.read_error
            | u32::from(s.torn_writes)
    }

    fn none(&self) -> bool {
        let n = self.network;
        let message = n.reset | n.drop | n.delay | n.duplicate | n.reorder;
        message
            | n.symmetric_partition
            | n.asymmetric_partition
            | self.crash
            | self.wal()
            | u32::from(self.cut_off)
            | u32::from(self.clock.nodes)
            | u32::from(self.lone.is_some())
            | u32::from(self.crash_all.is_some())
            == 0
    }
}

/// Records a digest of each op it executes, and replies with the op. Each
/// byte of a body is an event. With `grid`, every [`BLOCK_EVERY`]th op
/// writes a block at the next address, whose content is drawn from the
/// op's digest. Each checkpoint writes a root block at the next address
/// that holds the whole state, from which a replica restores it: every
/// digest, the next timestamp and every block written before it.
#[derive(Default)]
pub struct Recorder {
    pub digests: Vec<u128>,
    /// The first timestamp the next op may take: past every event so far.
    next: u64,
    grid: bool,
    /// The blocks written, in address order: the op that wrote each (a
    /// root: its checkpoint op), its reference and its type.
    pub blocks: Vec<(u64, Reference, BlockType)>,
    /// The type of the block being written.
    writing: Option<BlockType>,
    /// The checkpoints restored: by sync, or after a restart.
    pub restored: u64,
}

/// Bytes of a block's entry in a root block: op, address, checksum, type.
const ENTRY: usize = 8 + 8 + 16 + 8;

impl Recorder {
    /// Whether `block` holds what the block `reference` names was written
    /// with.
    pub fn holds(&self, reference: Reference, block: &[u8]) -> bool {
        let (op, _, kind) = *self
            .blocks
            .iter()
            .find(|(_, r, _)| *r == reference)
            .expect("a block written");
        let verified = grid::verify(reference, kind, &block[..BLOCK_SIZE]).is_ok();
        if kind != BlockType::PartData {
            return verified; // A root's checksum vouches for its content.
        }
        let mut expected = vec![0; BLOCK_SIZE - HEADER_SIZE];
        content(self.digests[op as usize - 1], &mut expected);
        verified && block[HEADER_SIZE..BLOCK_SIZE] == expected[..]
    }
}

/// The content of a block, after its header, from the digest of the op that
/// wrote it.
fn content(digest: u128, out: &mut [u8]) {
    let mut random = SplitMix64(digest as u64 ^ (digest >> 64) as u64);
    for word in out.chunks_exact_mut(8) {
        word.copy_from_slice(&random.next_u64().to_le_bytes());
    }
}

impl StateMachine for Recorder {
    fn execute(
        &mut self,
        op: u64,
        timestamp: u64,
        operation: Operation,
        body: &[u8],
        reply: &mut [u8],
    ) -> u32 {
        assert_eq!(
            op,
            self.digests.len() as u64 + 1,
            "ops are executed exactly once, in op order"
        );
        assert!(
            timestamp >= self.next,
            "invariant 5: op {op} has timestamp {timestamp}, below {} of the events before",
            self.next
        );
        self.next = timestamp + self.events(operation, body).max(1);
        let fields = [
            op.to_le_bytes(),
            timestamp.to_le_bytes(),
            [operation as u8; 8],
        ];
        self.digests
            .push(checksum(&[fields.concat().as_slice(), body].concat()));
        reply[..8].copy_from_slice(&op.to_le_bytes());
        8
    }

    fn events(&self, _: Operation, body: &[u8]) -> u64 {
        body.len() as u64
    }

    fn write(&mut self, block: &mut [u8]) -> Option<(u64, BlockType)> {
        let op = self.digests.len() as u64;
        if !self.grid || !op.is_multiple_of(BLOCK_EVERY) {
            return None;
        }
        content(self.digests[op as usize - 1], &mut block[HEADER_SIZE..]);
        self.writing = Some(BlockType::PartData);
        Some((self.blocks.len() as u64 + 1, BlockType::PartData))
    }

    fn written(&mut self, reference: Reference) {
        let op = self.digests.len() as u64;
        let kind = self.writing.take().expect("a block asked for");
        assert_eq!(
            reference.address,
            self.blocks.len() as u64 + 1,
            "no op ran in between"
        );
        self.blocks.push((op, reference, kind));
    }

    fn checkpoint(&mut self, block: &mut [u8]) -> Option<(u64, BlockType)> {
        let out = &mut block[HEADER_SIZE..];
        let (ops, blocks) = (self.digests.len(), self.blocks.len());
        assert!(
            24 + ops * 16 + blocks * ENTRY <= out.len(),
            "the state fits a block"
        );
        for (i, word) in [ops as u64, self.next, blocks as u64]
            .into_iter()
            .enumerate()
        {
            out[i * 8..i * 8 + 8].copy_from_slice(&word.to_le_bytes());
        }
        for (i, digest) in self.digests.iter().enumerate() {
            out[24 + i * 16..24 + i * 16 + 16].copy_from_slice(&digest.to_le_bytes());
        }
        for (i, &(op, reference, kind)) in self.blocks.iter().enumerate() {
            let at = 24 + ops * 16 + i * ENTRY;
            out[at..at + 8].copy_from_slice(&op.to_le_bytes());
            out[at + 8..at + 16].copy_from_slice(&reference.address.to_le_bytes());
            out[at + 16..at + 32].copy_from_slice(&reference.checksum.to_le_bytes());
            out[at + 32] = kind as u8;
        }
        self.writing = Some(BlockType::Manifest);
        Some((blocks as u64 + 1, BlockType::Manifest))
    }

    fn restore(&mut self, op: u64, root: Reference, content: &[u8]) {
        let word = |at: usize| u64::from_le_bytes(content[at..at + 8].try_into().expect("8"));
        let (ops, next, blocks) = (word(0) as usize, word(8), word(16) as usize);
        assert_eq!(ops as u64, op, "the root of checkpoint {op}");
        self.digests = (0..ops)
            .map(|i| u128::from_le_bytes(content[24 + i * 16..][..16].try_into().expect("16")))
            .collect();
        self.next = next;
        self.blocks = (0..blocks)
            .map(|i| {
                let at = 24 + ops * 16 + i * ENTRY;
                let reference = Reference {
                    address: word(at + 8),
                    checksum: u128::from_le_bytes(
                        content[at + 16..at + 32].try_into().expect("16"),
                    ),
                };
                let kind = match content[at + 32] == BlockType::Manifest as u8 {
                    true => BlockType::Manifest,
                    false => BlockType::PartData,
                };
                (word(at), reference, kind)
            })
            .collect();
        self.blocks.push((op, root, BlockType::Manifest));
        self.restored += 1;
    }

    fn blocks(&self) -> u64 {
        self.blocks.len() as u64
    }

    fn block(&self, index: u64) -> (Reference, BlockType) {
        let (_, reference, kind) = self.blocks[index as usize];
        (reference, kind)
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Outcome {
    /// The scheduler's trace.
    pub trace: u64,
    /// A hash of every deadline each timeout was armed with, and of each
    /// firing, by replica and timeout.
    pub firings: u64,
    /// Firings of each replica's heartbeat and suspicion timeouts.
    pub fired: Vec<[u64; 2]>,
    /// Commits each replica dispatched.
    pub commits: Vec<u64>,
    /// The first replica seen out of status normal, and when.
    pub left_normal: Option<(usize, u64)>,
    /// The digests of the ops each replica executed, in op order.
    pub executed: Vec<Vec<u128>>,
    /// Requests the primary took.
    pub requests: u64,
    /// Requests the primary refused as busy.
    pub busy: u64,
    /// Most prepares the primary held at once.
    pub pipeline_max: usize,
    /// Prepares the backups did not write because they did not extend the
    /// chain.
    pub gaps: u64,
    /// Replicas that crashed.
    pub crashed: Vec<usize>,
    /// The first crashed replica whose disk lacks an op it acknowledged.
    pub lost: Option<String>,
    /// The first truncation of a committed op, committed op missing from
    /// the primary at the end, or view not durable before it was used.
    pub broken: Option<String>,
    /// Ops truncated by all replicas.
    pub truncated: u64,
    /// The highest view a replica reached.
    pub view_max: u32,
    /// View changes that waited for repair, summed over the replicas.
    pub repairs: u64,
    /// Replicas alive at the end, neither crashed nor cut off.
    pub live: usize,
    /// In a run with faults: virtual time from the end of the faults to the
    /// first moment a primary in status normal had a view-change quorum in
    /// status normal in its view.
    pub recovered: Option<u64>,
    /// In a run with faults: virtual time from the end of the faults to the
    /// first moment every live replica's log was complete and identical:
    /// status normal in one view, the same head op and checksum, every op
    /// executed, and no slot known damaged.
    pub complete: Option<u64>,
    /// When the logs were not complete and identical at the end: each live
    /// replica's status, view, head, ops held and executed, and damaged
    /// slots.
    pub incomplete: Option<String>,
    /// When they were not, an op some live replica lacks or holds damaged
    /// that no other live replica holds undamaged, up to the highest head a
    /// live replica's log names, so an op whose header alone a live replica
    /// holds too: the only intact copies were on crashed replicas, so no
    /// repair can complete the log, and the completeness check does not
    /// apply.
    pub unrepairable: Option<u64>,
    /// Of an unrepairable op, when too few live replicas may nack it for a
    /// nack quorum, as those in recovering_head and those whose
    /// do_view_change would not nack it (`Replica::nacks`) never do, and no
    /// replica kept a copy of it past its log:
    /// it may have committed, so by design it blocks the view change
    /// (document 02 section 4) and the recovery check does not apply.
    pub stuck: Option<u64>,
    /// Prepares taken from repair, nack_prepare messages sent, and answers
    /// that an op was outside a peer's WAL, summed over the replicas.
    pub repaired: u64,
    pub nacks: u64,
    pub unavailable: u64,
    /// Storage faults injected, latency aside.
    pub storage_faults: u64,
    /// Crashed replicas whose header ring suffered a fault, so that their
    /// recovered head says nothing of invariant 6: not checked.
    pub unchecked_crashes: u64,
    /// While replica 0 is the primary of view 0: for each op it commits,
    /// when it prepared it and how long the commit took, in virtual time.
    pub commit_latencies: Vec<(u64, u64)>,
    /// Ops each replica prepared as a primary.
    pub prepared: Vec<u64>,
    /// Prepare messages replica 0 sent, at the end of the run, since its
    /// last restart: with no faults it is the primary throughout, and in
    /// ring replication sends each prepare to one replica only, unless a
    /// backup refused one for lack of room.
    pub primary_prepares: u64,
    /// Prepares the backups refused for lack of room, since their last
    /// restart (`Replica::refused`).
    pub refused: u64,
    /// The largest distance, in nanoseconds, from an op's timestamp to true
    /// time when its primary prepared it.
    pub timestamp_error: u64,
    /// The checksum of each replica's last op, which chains every header of
    /// its log and through them every body; zero for none.
    pub heads: Vec<u128>,
    /// With a [`LoneFault::Crash`]: virtual time from the crash to the first
    /// execution, by the primary of a later view than 0, of an op prepared
    /// in that view: the first write the group accepted again.
    pub failover: Option<u64>,
    /// With [`Faults::grid`]: the driver's reads that returned the block,
    /// and those that failed as unrepairable (and were issued again).
    pub grid_reads: u64,
    pub unrepairable_reads: u64,
    /// Summed over the replicas: blocks written back from a peer's copy,
    /// blocks offered that were not the ones asked for, blocks found
    /// unrepairable, damaged blocks the scrubbers found, and their cycles.
    pub grid_repaired: u64,
    pub grid_refused: u64,
    pub grid_unrepairable: u64,
    pub scrub_found: u64,
    pub scrub_cycles: u64,
    /// With [`Faults::grid`] and no other fault: the numbers of blocks
    /// written at which every replica's grid was recorded and the grids
    /// compared; and those at which the scrubbers were at different
    /// places.
    pub checkpoints: u64,
    pub positions_differ: u64,
    /// A read a live replica had not finished at the end.
    pub unread: Option<String>,
    /// Whether that read's block was beyond repair at the end: see
    /// [`beyond_repair`].
    pub unread_excused: bool,
    /// Whether the block of `grid_damaged` was beyond repair at the end:
    /// see [`beyond_repair`].
    pub damaged_excused: bool,
    /// A block a live replica's grid did not hold as written at the end.
    pub grid_damaged: Option<String>,
    /// Whether a live replica was still fetching at the end, and a block
    /// it had still to fetch was beyond repair: see [`beyond_repair`].
    pub fetch_blocked: bool,
    /// Restarts that finished loading, those that took status
    /// recovering_head, and those whose WAL the checker, reading it with
    /// document 01's recovery just before the restart, found with an
    /// uncertain head or short of the superblock's headers.
    pub restarts: u64,
    pub head_restarts: u64,
    pub uncertain_restarts: u64,
    /// Restarts that took status recovering_head with a head the checker
    /// found certain: the replica's log could not be checked against the
    /// headers it installed last.
    pub needless_head_restarts: u64,
    /// Of the uncertain restarts, those whose head is certain but whose WAL
    /// ends before the headers its superblock names begin, so that its log
    /// cannot be checked against them: a crash while it repaired toward a
    /// log it had adopted.
    pub gap_restarts: u64,
    /// Restarts that did not take status recovering_head with a head the
    /// checker found uncertain.
    pub missed_head_restarts: u64,
    /// Status changes seen, by status before and after (`Status as usize`).
    /// A restarted replica starts in status recovering.
    pub transitions: [[u64; 4]; 4],
    /// Crashes that took down the only intact copy of an op among the live
    /// replicas: once it restarts, repair brings that op to the others.
    pub sole_copies: u64,
    /// Crashes after which the head was damaged on purpose, of the header
    /// ring's entry and of the prepare ([`Faults::head_damage`]).
    pub head_damaged: [u64; 2],
    /// Live replicas at the end not in status recovering_head: fewer than
    /// a view-change quorum can start no view, by design.
    pub certain: usize,
    /// State syncs finished, and checkpoints adopted by them, summed over
    /// the replicas (one whose superblock update was durable when the
    /// replica crashed counts as adopted); crashes of a syncing replica
    /// ([`Plan::sync_crash`]).
    pub syncs: u64,
    pub adopted: u64,
    pub sync_crashes: u64,
    /// Of those, the crashes while asking for a checkpoint, adopting one
    /// (around the superblock update that is the commit point) and
    /// fetching its blocks.
    pub sync_crash_phases: [u64; 3],
    /// The crash armed while the lagging replica adopted a checkpoint, in
    /// [`Plan::sync_crash`] runs, if it fired: whether the checkpoint was
    /// durable then (past the commit point), and how the replica went on.
    pub adopt_crash: Option<(bool, AfterCrash)>,
    /// Runs where that crash was armed and the sync went past adopting
    /// first.
    pub adopt_missed: u64,
    /// Runs where that crash was armed and the replica crashed before it
    /// adopted.
    pub adopt_early: u64,
    /// sync_checkpoint messages the replicas received.
    pub sync_answers: u64,
    /// Checkpoints each replica took or synced to, compared with the
    /// others' at the same op (storage convergence); and the highest
    /// checkpoint op of each replica at the end.
    pub converged: u64,
    pub checkpoint_ops: Vec<u64>,
    /// When the lagging replica of [`Plan::lag`] was let back in, and
    /// whether the others had then executed the op it waits for, or the
    /// faults stopped first.
    pub lag_ended: Option<u64>,
    pub lagged_past: bool,
    /// Whether each replica was up at the end.
    pub up: Vec<bool>,
    /// Whether each replica was alive at the end and still asking its peers
    /// for a checkpoint to sync to (or adopting one), not loading one.
    pub asking: Vec<bool>,
    /// Live replicas at the end that name, or will name once their fetch
    /// ends, their checkpoint to one asking: those not syncing
    /// (`Replica::syncing`) and those fetching (`Replica::fetching`).
    pub naming: usize,
}

/// With [`Plan::corrupt`]: `block` of the state machines' blocks is
/// damaged at `at` on the replicas of `replicas`, a bit each, outside the
/// faults' bound.
#[derive(Clone, Copy, Debug)]
pub struct Corrupt {
    pub replicas: u8,
    pub at: u64,
    pub block: u64,
}

#[derive(Debug, Hash)]
enum Event {
    Tick,
    Wake,
}

/// The zones of a data file, with the grid cut to one sector: the replica
/// writes only its WAL.
pub(crate) fn zones() -> [u64; 4] {
    let mut zones = zone_sizes(FORMAT.grid_growth_step);
    zones[Zone::Grid as usize] = FORMAT.sector_size;
    zones
}

/// The zones of a data file of a run of `requests` ops: with `grid`, a
/// grid of at least [`GRID_BLOCKS`] blocks, room for every block the ops
/// write; without, room for the root block of each checkpoint.
fn zones_of(grid: bool, requests: u64) -> [u64; 4] {
    let mut zones = zones();
    let roots = requests / FORMAT.checkpoint_interval_ops;
    let blocks = match grid {
        true => GRID_BLOCKS.max(requests / BLOCK_EVERY + roots),
        false => roots,
    };
    if blocks > 0 {
        zones[Zone::Grid as usize] = blocks * BLOCK_SIZE as u64;
    }
    zones
}

/// A request of `body` from client 1, number `number`.
fn request(cluster: u128, group: u32, number: u32, body: &[u8]) -> Header {
    // A valid header to start from, whose fields are then set.
    let mut bytes = [0; FORMAT.header_size as usize];
    seal(&mut bytes, FORMAT.header_size as u32, 0);
    let mut header = *Header::decode(&bytes).expect("sealed");
    header.op = 0.into();
    header.cluster = cluster.into();
    header.group = group.into();
    header.client = 1.into();
    header.request = number.into();
    header.command = Command::Request as u8;
    header.operation = Operation::Insert as u8;
    header.version = VERSION;
    header.seal(body);
    header
}

/// The earliest time a node that runs has a completion due.
fn ready(nodes: &[Node], faults: Faults) -> Option<u64> {
    let running = |i: &usize| faults.cut_off & 1 << i == 0;
    (0..nodes.len())
        .filter(running)
        .filter_map(|i| nodes[i].ready_at())
        .min()
}

/// Writes the formatted superblock zone of `identity` to `disk`, as
/// `granite format` does.
fn format(disk: &mut Disk, identity: Identity, pool: &MessagePool) {
    let zone = superblock::format(identity);
    let mut buffer = pool.acquire().expect("a buffer to format with");
    buffer.bytes_mut().expect("only handle")[..zone.len()].copy_from_slice(&zone);
    let len = u32::try_from(zone.len()).expect("the zone fits a message");
    disk.write(0, Zone::Superblock, 0, len, buffer)
        .expect("an idle disk has room");
    for _ in 0..1_000_000 {
        if let Some(completion) = disk.poll() {
            let granite_io::Completion::Write { result, .. } = completion else {
                unreachable!("only the write is in flight");
            };
            result.expect("formatting fails");
            return;
        }
    }
    panic!("formatting a disk does not finish");
}

/// Recovers the WAL on the disk of a crashed node and returns its head, and
/// whether the head is uncertain.
fn recovered_head(disk: &mut Disk, pool: &MessagePool) -> (u64, bool) {
    let mut recovery = Recovery::new(0);
    for _ in 0..1_000_000 {
        if recovery.done() {
            return (recovery.head(), recovery.uncertain());
        }
        recovery.pump(disk, pool);
        while let Some(completion) = disk.poll() {
            recovery.complete(disk, pool, completion);
        }
    }
    panic!("recovery of a crashed replica's WAL does not finish");
}

/// Opens the superblock on the disk of a crashed node and returns its view,
/// its log_view, the first op of the headers it names, or 0, and its
/// checkpoint op.
fn durable_views(
    disk: &mut Disk,
    identity: Identity,
    pool: &MessagePool,
) -> Result<(u32, u32, u64, u64), OpenError> {
    let buffer = pool.acquire().expect("a buffer for the superblock");
    let mut superblock = Superblock::new(identity, 0, buffer);
    superblock.open(disk);
    for _ in 0..1_000_000 {
        superblock.resume(disk);
        if let Some(completion) = disk.poll()
            && let Some(result) = superblock.complete(disk, completion)
        {
            let vsr = &superblock.record().expect("opened").vsr;
            let first = vsr.headers.first().map_or(0, |h| {
                Header::decode(h)
                    .expect("a header the replica wrote")
                    .op
                    .get()
            });
            return result.map(|()| (vsr.view, vsr.log_view, first, vsr.checkpoint_op));
        }
    }
    panic!("opening a crashed replica's superblock does not finish");
}

/// What the checkers keep across a run.
#[derive(Default)]
struct Watch {
    /// Ops executed by any replica, as (op, checksum), each with the lowest
    /// view a replica executed it in: each was committed, in that view or
    /// an earlier one.
    committed: BTreeMap<(u64, u128), u32>,
    /// Per replica: commit_min and truncations already looked at, and the
    /// last view and status logged.
    executed: Vec<u64>,
    truncations: Vec<u64>,
    seen: Vec<(u32, bool)>,
}

impl Watch {
    /// Takes the ops replica `i` executed since the last look.
    fn executed(&mut self, i: usize, replica: &Replica<'_, Recorder>) {
        for op in self.executed[i] + 1..=replica.commit_min() {
            let Some(header) = replica.prepare_header(op) else {
                // Executed by the replicas whose checkpoint it loaded.
                assert!(op <= replica.checkpoint_op(), "an op just executed is held");
                continue;
            };
            let view = self
                .committed
                .entry((op, header.checksum.get()))
                .or_insert(replica.view());
            *view = (*view).min(replica.view());
        }
        self.executed[i] = replica.commit_min();
    }

    /// Invariant 2: a committed op the primary `p` of view `view` lacks, of
    /// those committed in its view or an earlier one.
    fn lacks(&self, p: usize, primary: &Replica<'_, Recorder>) -> Option<String> {
        let view = primary.view();
        let (&(op, _), _) = self.committed.iter().find(|&(&(op, checksum), &at)| {
            at <= view
                && (op > primary.op()
                    || primary
                        .prepare_header(op)
                        .is_some_and(|h| h.checksum.get() != checksum))
        })?;
        Some(format!(
            "the primary {p} of view {view} lacks committed op {op}"
        ))
    }

    /// Compares the ops replica `i` truncated since the last look with those
    /// committed in the view it truncated them in or an earlier one.
    fn truncated(&mut self, i: usize, replica: &Replica<'_, Recorder>) -> Option<String> {
        let new = replica.truncations() - self.truncations[i];
        self.truncations[i] = replica.truncations();
        let kept = replica.truncated();
        assert!(
            new <= kept.len() as u64,
            "replica {i} truncated more ops in one step than it keeps for the checker"
        );
        let skip = kept.len() - new as usize;
        kept.iter()
            .skip(skip)
            .find(|&&(op, checksum, view)| {
                self.committed
                    .get(&(op, checksum))
                    .is_some_and(|&at| at <= view)
            })
            .map(|(op, ..)| format!("replica {i} truncated op {op}, which was committed"))
    }
}

/// How a run loads the group, and for how long it runs.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// Requests the load generator hands the primary.
    pub requests: u64,
    /// A burst of requests comes on one tick in this many.
    pub burst_every: u64,
    /// Virtual time the run runs.
    pub duration: u64,
    /// When the replicas of [`Faults::cut_off`] start to run, if ever.
    pub release: Option<u64>,
    /// With [`Faults::grid`]: the driver reads blocks, and a block is
    /// damaged on purpose.
    pub reads: bool,
    pub corrupt: Option<Corrupt>,
    /// A replica partitioned from the others, both ways, from the start
    /// until one of them has executed the op, or the faults stop: one that
    /// lags further than their WALs reach, and catches up by state sync.
    pub lag: Option<(usize, u64)>,
    /// Chance per tick, in millionths, that the lagging replica of `lag`
    /// crashes while it syncs, up to [`SYNC_CRASHES`] times; it restarts as
    /// any crashed replica does.
    pub sync_crash: u32,
    /// A replica whose sync_checkpoint messages are rewritten on receipt to
    /// name a checkpoint one interval past its own: a lying peer.
    pub liar: Option<usize>,
}

/// Most crashes of a syncing replica in a run with [`Plan::sync_crash`].
pub const SYNC_CRASHES: u64 = 8;

impl Plan {
    /// The plan of a seed's runs: [`REQUESTS`] for `DURATION`, or with
    /// network, crash or storage faults [`FAULT_REQUESTS`] spread over the
    /// fault phase, for [`FAULT_DURATION`].
    pub fn of(faults: Faults) -> Plan {
        let (requests, burst_every, duration) = if faults.active() {
            (FAULT_REQUESTS, FAULT_BURST_EVERY, FAULT_DURATION)
        } else {
            (REQUESTS, 1, DURATION)
        };
        Plan {
            requests,
            burst_every,
            duration,
            release: None,
            reads: true,
            corrupt: None,
            lag: None,
            sync_crash: 0,
            liar: None,
        }
    }
}

/// Runs a group of `replicas` replicas of `cluster` and `group` from `seed`
/// by [`Plan::of`] `faults`, injecting them.
pub fn run(
    seed: u64,
    replicas: u8,
    cluster: u128,
    group: u32,
    faults: Faults,
    pool: &MessagePool,
    log: &mut Log,
) -> Outcome {
    let plan = Plan::of(faults);
    run_plan(seed, replicas, cluster, group, faults, plan, pool, log)
}

/// Runs a group as [`run`] does, by `plan`.
#[allow(
    clippy::too_many_arguments,
    reason = "the arguments of `run` and its plan"
)]
pub fn run_plan(
    seed: u64,
    replicas: u8,
    cluster: u128,
    group: u32,
    mut faults: Faults,
    plan: Plan,
    pool: &MessagePool,
    log: &mut Log,
) -> Outcome {
    let n = usize::from(replicas);
    let active = faults.active();
    let (duration, requests) = (plan.duration, plan.requests);
    let partitions = faults.network.symmetric_partition | faults.network.asymmetric_partition != 0;
    if let Some(lone) = faults.lone {
        assert!(lone.replica < n && lone.at > 0);
        assert!(lone.at.is_multiple_of(TICK) && lone.length.is_multiple_of(TICK));
    }
    assert!(
        faults
            .crash_all
            .is_none_or(|at| at.is_multiple_of(TICK) && at < FAULT_TIME)
    );
    let crash_at = (faults.lone)
        .filter(|l| l.fault == LoneFault::Crash)
        .map(|l| l.at);
    // Room for the wake-ups an earlier one superseded, still queued.
    let mut sim = Scheduler::new(seed, 1_000);
    let storage = Group::new(n, n / 2 + 1, zones_of(faults.grid, requests));
    let fabric = Fabric::new(faults.network, Latency::DATA_CENTER, 64, &mut sim);
    let process = node::Faults {
        crash: faults.crash,
        ..node::Faults::default()
    };
    let identity = |replica| Identity {
        cluster,
        group,
        replica,
    };
    let mut nodes: Vec<Node> = (0..n)
        .map(|i| {
            let mut disk = Disk::new(&storage, i, DISK_CAPACITY, faults.storage, &mut sim);
            disk.limit_faults(match (faults.grid, faults.grid_and_wal) {
                (true, false) => &[Zone::Grid],
                (true, true) => &[Zone::Grid, Zone::WalHeaders, Zone::WalPrepares],
                (false, _) => &[Zone::WalHeaders, Zone::WalPrepares],
            });
            format(&mut disk, identity(i as u8), pool);
            let nic = Nic::new(&fabric, Peer(i as u64), NIC_CAPACITY, &mut sim);
            Node::with_faults(disk, nic, process, &mut sim)
        })
        .collect();
    let mut loops: Vec<EventLoop> = (0..n)
        .map(|_| EventLoop::new(BUDGETS, COMPLETIONS, TICK, 0))
        .collect();
    for l in &mut loops {
        l.assert_slices();
    }
    let peers: Vec<Peer> = (0..replicas).map(|i| Peer(u64::from(i))).collect();
    let config = |replica: usize| Config {
        cluster,
        group,
        replica: replica as u8,
        peers: peers.clone(),
    };
    let recorder = || Recorder {
        grid: faults.grid,
        ..Recorder::default()
    };
    let mut group_replicas: Vec<Option<Replica<'_, Recorder>>> = (0..n)
        .map(|i| {
            let mut replica = Replica::new(&mut nodes[i], config(i), recorder(), pool);
            replica.set_ring(!faults.direct);
            Some(replica)
        })
        .collect();
    let mut outcome = Outcome {
        fired: vec![[0; 2]; n],
        executed: vec![Vec::new(); n],
        commits: vec![0; n],
        prepared: vec![0; n],
        heads: vec![0; n],
        checkpoint_ops: vec![0; n],
        ..Outcome::default()
    };
    // Clock faults draw from their own generator, so that enabling them
    // leaves the rest of the run alone.
    let mut clocks = SplitMix64(seed ^ 0x434c_4f43_4b53);
    let draw = |random: &mut SplitMix64, (lower, upper): (i64, i64)| {
        let span = u64::try_from(i128::from(upper) - i128::from(lower) + 1).expect("a range");
        lower + i64::try_from(random.next_u64() % span).expect("in the range")
    };
    let clock = faults.clock;
    let skewed = move |i: usize| clock.nodes & 1 << i != 0;
    let skews: Vec<Skew> = (0..n)
        .map(|i| match skewed(i) {
            true => Skew {
                offset: draw(&mut clocks, clock.offset),
                drift: draw(&mut clocks, (-clock.drift, clock.drift)),
            },
            false => Skew::default(),
        })
        .collect();
    for (node, skew) in nodes.iter_mut().zip(&skews) {
        node.skew = *skew;
    }
    // The last op each replica held, to find those it then prepared.
    let mut stamped = vec![0; n];
    let mut watch = Watch {
        executed: vec![0; n],
        truncations: vec![0; n],
        seen: vec![(0, true); n],
        ..Watch::default()
    };
    let view_quorum = n / 2 + 1;
    let mut firings = SplitMix64(0);
    let mut deadlines = vec![[None; 2]; n];
    let mut load = SplitMix64(seed ^ 0x4c4f_4144);
    let mut body = [0; LARGEST_BODY as usize];
    let mut network_faults = Vec::new();
    let mut wake = None;
    let mut quiet = !active;
    // Replicas whose header ring suffered a write fault.
    let mut header_faults = vec![false; n];
    // Ops replica 0 prepared and has not committed, with when.
    let mut prepared = std::collections::VecDeque::new();
    let mut prepared_up_to = 0;
    // Replicas that started a view as its primary in this round.
    let mut started = Vec::with_capacity(n);
    // The driver's reads at each replica: the block, and whether the read
    // is in flight, or failed as unrepairable and is to be issued again.
    let mut reads: Vec<Vec<(Reference, BlockType, bool)>> = vec![Vec::new(); n];
    let mut choose = SplitMix64(seed ^ 0x4752_4944);
    let mut seen = vec![BTreeMap::new(); n];
    // Restarts, from their own generator: when each crashed replica
    // restarts, whether it is loading its state, and whether the checker
    // found its head uncertain just before.
    let mut restarts = SplitMix64(seed ^ 0x5245_5354_4152_5453);
    let victim = (restarts.next_u64() % n as u64) as usize;
    let mut restart_at: Vec<Option<u64>> = vec![None; n];
    let mut opening = vec![false; n];
    let mut uncertain = vec![false; n];
    let mut status = vec![Status::Normal; n];
    let lone_crash =
        |i: usize| (faults.lone).is_some_and(|l| l.replica == i && l.fault == LoneFault::Crash);
    if let Some(liar) = plan.liar {
        fabric.tamper(Peer(liar as u64), lie);
    }
    // Storage convergence: each checkpoint as the first replica to reach it
    // recorded it, and the last one each replica was compared at.
    let mut converge = Converge {
        first: BTreeMap::new(),
        looked: vec![0; n],
    };
    let mut lagging = plan.lag;
    let mut crashes = SplitMix64(seed ^ 0x5359_4e43);
    // The targeted crash while adopting: armed once, with the checkpoint's
    // op, then waiting for the restart to see how it went on.
    let (mut adopt_armed, mut adopt_done, mut adopt_restart) = (false, false, None);
    // The checkpoint the lagging replica adopted when it crashed, and
    // whether that was the armed crash, until its disk is read.
    let mut adopt_pending: Option<(u64, bool)> = None;
    sim.schedule(TICK, Event::Tick).expect("room");
    while sim.now() < duration && (active || crash_at.is_some() || outcome.left_normal.is_none()) {
        let now = sim.now();
        // Iterate every loop, then again while any node has a completion due.
        let (mut first, mut rounds) = (true, 0);
        while first || ready(&nodes, faults).is_some_and(|at| at <= now) {
            first = false;
            // Work that keeps coming due at one time, the clock never
            // moving, fails the run as hung, as a stalled log does.
            rounds += 1;
            assert!(
                rounds < ROUNDS_MAX,
                "{HANG}: {rounds} rounds of the event loops at {now} ns without the clock moving"
            );
            for i in 0..n {
                let Some(replica) = group_replicas[i].as_mut() else {
                    continue;
                };
                // A paused or busy process does not run, its timeouts
                // included.
                if faults.cut_off & 1 << i != 0 || !nodes[i].running() {
                    continue;
                }
                loops[i].iterate(&mut nodes[i], replica);
                if plan.sync_crash > 0 && plan.lag.is_some_and(|(r, _)| r == i) && !nodes[i].down()
                {
                    // Once per run, before quiet: a crash at a seed-drawn
                    // write or fsync of the superblock update that adopts a
                    // checkpoint. It is armed when the replica starts asking,
                    // as an adoption runs its update within an iteration,
                    // and an asking replica writes nothing else but a view
                    // change's superblock update.
                    let asking = replica.syncing() && !replica.fetching();
                    match (asking, adopt_armed) {
                        (true, false) if !adopt_done && !quiet => {
                            (adopt_done, adopt_armed) = (true, true);
                            let at = crashes.next_u64() % ADOPT_BOUNDARIES;
                            nodes[i].crash_at_write(Some(u32::try_from(at).expect("small")));
                            log.push(now, LogEvent::Note("adopt crash armed", at));
                        }
                        (false, true) => {
                            nodes[i].crash_at_write(None);
                            adopt_armed = false;
                            outcome.adopt_missed += 1;
                        }
                        _ => {}
                    }
                }
                if replica.status() != status[i] {
                    outcome.transitions[status[i] as usize][replica.status() as usize] += 1;
                    status[i] = replica.status();
                }
                if opening[i] && !replica.opening() {
                    opening[i] = false;
                    // How the replica the armed crash hit while adopting
                    // goes on: from the checkpoint it adopted, or not.
                    if let Some(target) =
                        adopt_restart.take_if(|_| plan.lag.is_some_and(|(r, _)| r == i))
                        && let Some((_, after)) = outcome.adopt_crash.as_mut()
                    {
                        *after = if replica.checkpoint_op() >= target {
                            AfterCrash::ResumedFetch
                        } else {
                            AfterCrash::RestartedSync
                        };
                    }
                    if !quiet {
                        nodes[i].disk.set_faults(faults.storage);
                    }
                    let head = replica.status() == Status::RecoveringHead;
                    outcome.restarts += 1;
                    outcome.head_restarts += u64::from(head);
                    outcome.uncertain_restarts += u64::from(uncertain[i]);
                    outcome.needless_head_restarts += u64::from(head && !uncertain[i]);
                    outcome.missed_head_restarts += u64::from(uncertain[i] && !head);
                    let note = if head { "recovering_head" } else { "recovered" };
                    log.push(now, LogEvent::Note(note, i as u64));
                }
                while let Some((reference, result)) = replica.take_read() {
                    let k = (reads[i].iter())
                        .position(|&(r, _, issued)| r == reference && issued)
                        .expect("a read the driver issued");
                    match result {
                        Ok(block) => {
                            reads[i].swap_remove(k);
                            outcome.grid_reads += 1;
                            if !replica.state_machine().holds(reference, block.bytes()) {
                                outcome.broken.get_or_insert(format!(
                                    "replica {i} read block {} with content it was not written with",
                                    reference.address
                                ));
                            }
                        }
                        Err(GridError::Unrepairable) => {
                            reads[i][k].2 = false;
                            outcome.unrepairable_reads += 1;
                        }
                    }
                }
                for (t, timeout) in replica.timeouts().into_iter().enumerate() {
                    let fired = timeout.fired() > outcome.fired[i][t];
                    if fired || timeout.deadline() != deadlines[i][t] {
                        let at = timeout.deadline().unwrap_or(u64::MAX);
                        let word = at ^ (fired as u64) << 63 ^ (i as u64) << 56 ^ (t as u64) << 48;
                        firings = SplitMix64(firings.next_u64() ^ word);
                    }
                    deadlines[i][t] = timeout.deadline();
                    while outcome.fired[i][t] < timeout.fired() {
                        outcome.fired[i][t] += 1;
                        log.push(now, LogEvent::Note(["heartbeat", "suspicion"][t], i as u64));
                    }
                }
                let state = (replica.view(), replica.status() == Status::Normal);
                if state != watch.seen[i] {
                    watch.seen[i] = state;
                    if state.1 && state.0 as usize % n == i {
                        started.push(i);
                    }
                    let note = if state.1 { "normal" } else { "view_change" };
                    log.push(
                        now,
                        LogEvent::Note(note, u64::from(state.0) << 8 | i as u64),
                    );
                }
                if replica.status() != Status::Normal && outcome.left_normal.is_none() {
                    outcome.left_normal = Some((i, now));
                }
                if i == 0 {
                    outcome.pipeline_max = outcome.pipeline_max.max(replica.pipeline());
                }
                // The ops a primary just prepared in its view, against true
                // time.
                let primary =
                    replica.status() == Status::Normal && replica.view() as usize % n == i;
                for op in stamped[i].min(replica.op()) + 1..=replica.op() {
                    if let Some(header) = replica.prepare_header(op)
                        && primary
                        && header.view.get() == replica.view()
                    {
                        outcome.prepared[i] += 1;
                        let truth = i128::from(REALTIME_START) + i128::from(now);
                        let error = (i128::from(header.timestamp.get()) - truth).unsigned_abs();
                        let error = u64::try_from(error).expect("fits");
                        outcome.timestamp_error = outcome.timestamp_error.max(error);
                    }
                }
                stamped[i] = replica.op();
                if let Some(crash) = crash_at
                    && outcome.failover.is_none()
                    && primary
                    && replica.view() > 0
                    && (replica.prepare_header(replica.commit_min()))
                        .is_some_and(|h| h.view.get() == replica.view())
                {
                    outcome.failover = Some(now - crash);
                    log.push(now, LogEvent::Note("failover", now - crash));
                }
                // Commit latency at replica 0 while it is the primary of view 0.
                if i == 0 && replica.view() == 0 && replica.status() == Status::Normal {
                    for op in prepared_up_to + 1..=replica.op() {
                        prepared.push_back((op, now));
                    }
                    prepared_up_to = replica.op();
                    while let Some(&(op, at)) = prepared.front()
                        && op <= replica.commit_max()
                    {
                        prepared.pop_front();
                        outcome.commit_latencies.push((at, now - at));
                    }
                }
            }
            // Executions first: a truncation and an execution of the same
            // moment are compared.
            for (i, replica) in group_replicas.iter().enumerate() {
                if let Some(replica) = replica {
                    watch.executed(i, replica);
                }
            }
            for (i, replica) in group_replicas.iter().enumerate() {
                if let Some(replica) = replica
                    && let Some(broken) = watch.truncated(i, replica)
                {
                    outcome.broken.get_or_insert(broken);
                }
            }
            // No primary starts its view without a committed op.
            for p in started.drain(..) {
                if let Some(primary) = &group_replicas[p]
                    && let Some(broken) = watch.lacks(p, primary)
                {
                    outcome.broken.get_or_insert(broken);
                }
            }
            for (i, node) in nodes.iter_mut().enumerate() {
                for fault in node.disk.faults() {
                    let header_ring = matches!(fault.range, Some((Zone::WalHeaders, ..)));
                    header_faults[i] |= header_ring
                        && !matches!(
                            fault.kind,
                            FaultKind::TornWrite
                                | FaultKind::Latency { .. }
                                | FaultKind::MisdirectedRead { .. }
                                | FaultKind::ReadError
                        );
                    if !matches!(fault.kind, FaultKind::Latency { .. }) {
                        outcome.storage_faults += 1;
                    }
                    log.push(now, LogEvent::Storage { node: i, fault });
                }
            }
            if faults.grid && !active {
                grid_checkpoint(&group_replicas, &nodes, &mut seen, &mut outcome);
            }
            converge.check(&group_replicas, &nodes, &mut outcome);
            for i in 0..n {
                if nodes[i].down() && group_replicas[i].is_some() {
                    // An op whose only intact copy goes down with it.
                    let before = unrepairable(&group_replicas, &nodes, &watch.committed, faults);
                    let replica = group_replicas[i].take().expect("live");
                    let adopting = replica.adopting();
                    let sole = before.is_none()
                        && unrepairable(&group_replicas, &nodes, &watch.committed, faults)
                            .is_some();
                    outcome.sole_copies += u64::from(sole);
                    reads[i].clear();
                    let storage = if quiet {
                        storage::Faults::default()
                    } else {
                        faults.storage
                    };
                    let (head, restartable) = crashed(
                        i,
                        replica,
                        &mut nodes[i],
                        &mut outcome,
                        pool,
                        identity(i as u8),
                        header_faults[i],
                        storage,
                    );
                    log.push(now, LogEvent::Note("crash", i as u64));
                    // A crash while adopting a checkpoint: once its superblock
                    // update is durable, the checkpoint is adopted, though
                    // the replica never got to load it. Writes it submitted
                    // may still land, so the disk is read at its restart, or
                    // at the end of the run.
                    if let Some(target) = adopting
                        && plan.lag.is_some_and(|(r, _)| r == i)
                    {
                        adopt_pending = Some((target, adopt_armed));
                    }
                    if plan.lag.is_some_and(|(r, _)| r == i) && adopt_armed {
                        adopt_armed = false;
                        // The armed crash, or another, came before the update.
                        outcome.adopt_early += u64::from(adopting.is_none());
                    }
                    if !faults.restart || lone_crash(i) || !restartable {
                        continue;
                    }
                    let roll = restarts.next_u64() % u64::from(storage::MILLION);
                    if i == victim && head > 0 && roll < u64::from(faults.head_damage) {
                        let entry = restarts.next_u64() & 1 == 0;
                        damage_head(&mut nodes[i].disk, head, entry);
                        outcome.head_damaged[usize::from(!entry)] += 1;
                        log.push(now, LogEvent::Note("damage head", i as u64));
                    }
                    restart_at[i] = Some(now + TICK + restarts.next_u64() % RESTART_DELAY);
                }
            }
        }
        if quiet && outcome.recovered.is_none() && active {
            let live = |i: &usize| faults.cut_off & 1 << i == 0;
            let normal = |i: usize| {
                group_replicas[i]
                    .as_ref()
                    .filter(|r| r.status() == Status::Normal)
                    .map(Replica::view)
            };
            let recovered = (0..n).filter(live).any(|p| {
                normal(p).is_some_and(|view| {
                    view as usize % n == p
                        && (0..n)
                            .filter(live)
                            .filter(|&r| normal(r) == Some(view))
                            .count()
                            >= view_quorum
                })
            });
            if recovered {
                outcome.recovered = Some(now - FAULT_TIME);
            }
        }
        if quiet
            && outcome.complete.is_none()
            && active
            && complete(&group_replicas, faults).is_ok()
        {
            outcome.complete = Some(now - FAULT_TIME);
            // Complete logs hold every op committed, through every crash and
            // restart: those of a group that crashed at once too.
            let live: Vec<_> = (0..n)
                .filter(|i| faults.cut_off & 1 << i == 0)
                .filter_map(|i| group_replicas[i].as_ref().map(|r| (i, r)))
                .collect();
            let forgot = live
                .iter()
                .filter(|_| live.len() >= view_quorum)
                .find_map(|(i, r)| {
                    let lacks = |&&(op, c): &&(u64, u128)| {
                        let covered = op <= r.checkpoint_op();
                        !covered && r.prepare_header(op).is_none_or(|h| h.checksum.get() != c)
                    };
                    let (op, _) = watch.committed.keys().find(lacks)?;
                    Some(format!(
                        "replica {i}'s complete log lacks op {op}, which was committed"
                    ))
                });
            if let Some(forgot) = forgot {
                outcome.broken.get_or_insert(forgot);
            }
        }
        fabric.faults(&mut network_faults);
        for fault in network_faults.drain(..) {
            log.push(now, LogEvent::Network(fault));
        }
        if let Some(at) = ready(&nodes, faults)
            && wake.is_none_or(|w| at < w)
        {
            sim.schedule(at, Event::Wake).expect("room");
            wake = Some(at);
        }
        match sim.step().expect("the tick is always scheduled") {
            Event::Tick => {
                sim.schedule(sim.now() + TICK, Event::Tick).expect("room");
                if !quiet && sim.now() >= FAULT_TIME {
                    quiet = true;
                    fabric.set_faults(network::Faults::default());
                    for (node, skew) in nodes.iter_mut().zip(&skews) {
                        node.set_faults(node::Faults::default());
                        node.disk.set_faults(storage::Faults::default());
                        // The clock is set right again.
                        node.skew.offset = skew.offset;
                    }
                    log.push(sim.now(), LogEvent::Note("quiet", 0));
                }
                for i in (0..n).filter(|&i| skewed(i) && !quiet && clock.step > 0) {
                    if clocks.next_u64() % u64::from(storage::MILLION) < u64::from(clock.step) {
                        let max = clock.step_max;
                        nodes[i].skew.offset += draw(&mut clocks, (-max, max));
                        log.push(sim.now(), LogEvent::Note("clock step", i as u64));
                    }
                }
                if partitions && !quiet {
                    fabric.tick();
                }
                if let Some(lone) = faults.lone {
                    lone_fault(lone, sim.now(), &mut nodes, &fabric, faults, log);
                }
                if let Some((r, until)) = lagging {
                    let executed = (0..n)
                        .filter(|&j| j != r)
                        .filter_map(|j| group_replicas[j].as_ref().map(Replica::commit_min))
                        .max();
                    let past = executed.is_some_and(|op| op >= until);
                    // At the latest when the faults stop, as a partition; with
                    // none, once the others are past.
                    if past || quiet && active {
                        lagging = None;
                        outcome.lagged_past = past;
                        fabric.set_faults(if quiet {
                            network::Faults::default()
                        } else {
                            faults.network
                        });
                        outcome.lag_ended = Some(sim.now());
                        log.push(sim.now(), LogEvent::Note("lag ends", r as u64));
                    } else {
                        // Again on every tick: a partition fault's heal
                        // would end it.
                        for j in (0..n).filter(|&j| j != r) {
                            fabric.block(Peer(j as u64), Peer(r as u64));
                            fabric.block(Peer(r as u64), Peer(j as u64));
                        }
                    }
                }
                if let Some((r, _)) = plan.lag
                    && plan.sync_crash > 0
                    && !quiet
                    && outcome.sync_crashes < SYNC_CRASHES
                    && group_replicas[r].as_ref().is_some_and(Replica::syncing)
                    && !nodes[r].down()
                    && crashes.next_u64() % u64::from(storage::MILLION) < u64::from(plan.sync_crash)
                {
                    let replica = group_replicas[r].as_ref().expect("syncing");
                    let phase = usize::from(replica.adopting().is_some())
                        + 2 * usize::from(replica.fetching());
                    outcome.sync_crash_phases[phase] += 1;
                    nodes[r].crash();
                    outcome.sync_crashes += 1;
                    log.push(sim.now(), LogEvent::Note("sync crash", r as u64));
                }
                if faults.crash_all == Some(sim.now()) {
                    for node in nodes.iter_mut().filter(|node| !node.down()) {
                        node.crash();
                    }
                    log.push(sim.now(), LogEvent::Note("crash all", 0));
                }
                // Crashed replicas restart when due, and all at once when the
                // faults stop.
                for i in 0..n {
                    if restart_at[i].is_some_and(|at| quiet || at <= sim.now()) {
                        restart_at[i] = None;
                        nodes[i].disk.set_faults(storage::Faults::default());
                        // The replica reads its disk with no fault until it is
                        // open, as the checker did: they find the same head.
                        // It cannot check its log either when its WAL ends
                        // before the headers its superblock names begin.
                        let (head, damaged) = recovered_head(&mut nodes[i].disk, pool);
                        let views = durable_views(&mut nodes[i].disk, identity(i as u8), pool);
                        let gap = views.is_ok_and(|(_, _, first, checkpoint)| {
                            head.max(checkpoint) + 1 < first
                        });
                        if plan.lag.is_some_and(|(r, _)| r == i)
                            && let Some((target, armed)) = adopt_pending.take()
                        {
                            let durable = views.is_ok_and(|(.., checkpoint)| checkpoint >= target);
                            settled(&mut outcome, durable, armed);
                            adopt_restart = armed.then_some(target);
                        }
                        uncertain[i] = damaged || gap;
                        outcome.gap_restarts += u64::from(gap && !damaged);
                        nodes[i].restart();
                        let mut replica = Replica::open(&mut nodes[i], config(i), recorder(), pool);
                        replica.set_ring(!faults.direct);
                        group_replicas[i] = Some(replica);
                        (watch.executed[i], watch.truncations[i], stamped[i]) = (0, 0, 0);
                        (outcome.fired[i], deadlines[i]) = ([0; 2], [None; 2]);
                        (opening[i], status[i]) = (true, Status::Recovering);
                        log.push(sim.now(), LogEvent::Note("restart", i as u64));
                    }
                }
                if let Some(corrupt) = plan.corrupt
                    && sim.now() == corrupt.at
                {
                    for (i, replica) in group_replicas.iter().enumerate() {
                        if let Some(replica) = replica
                            && corrupt.replicas & 1 << i != 0
                        {
                            let (_, reference, _) =
                                replica.state_machine().blocks[corrupt.block as usize];
                            let offset = (reference.address - 1) * BLOCK_SIZE as u64;
                            nodes[i]
                                .disk
                                .damage(Zone::Grid, offset + FORMAT.sector_size);
                            log.push(sim.now(), LogEvent::Note("damage", i as u64));
                        }
                    }
                }
                // New reads stop before the end, and with faults when they
                // stop, so that only the scrubber finds the damage nothing
                // read; reads to issue again do not stop.
                let new_reads = sim.now() + READS_STOP < duration && !(active && quiet);
                if faults.grid && plan.reads {
                    for i in (0..n).filter(|&i| faults.cut_off & 1 << i == 0) {
                        let Some(replica) = group_replicas[i].as_mut() else {
                            continue;
                        };
                        let blocks = replica.state_machine().blocks.len() as u64;
                        if new_reads
                            && blocks > 0
                            && reads[i].len() < DRIVER_READS
                            && choose.next_u64().is_multiple_of(4)
                        {
                            let index = (choose.next_u64() % blocks) as usize;
                            let (_, reference, kind) = replica.state_machine().blocks[index];
                            reads[i].push((reference, kind, false));
                        }
                        for read in reads[i].iter_mut().filter(|(_, _, issued)| !issued) {
                            let issued = replica.read_block(&mut nodes[i], read.0, read.1);
                            read.2 = issued.is_ok();
                        }
                    }
                }
                if plan.release.is_some_and(|at| sim.now() >= at) && faults.cut_off != 0 {
                    faults.cut_off = 0;
                    log.push(sim.now(), LogEvent::Note("release", 0));
                }
                if plan.burst_every > 1 && !load.next_u64().is_multiple_of(plan.burst_every) {
                    continue;
                }
                // A burst of requests, each refused one tried again later.
                let burst = load.next_u64() % (BURST_MAX + 1);
                let primary = (0..n)
                    .filter(|&i| {
                        group_replicas[i].as_ref().is_some_and(|r| {
                            r.status() == Status::Normal && r.view() as usize % n == i
                        })
                    })
                    .max_by_key(|&i| group_replicas[i].as_ref().map(Replica::view));
                for _ in 0..burst {
                    let Some(p) = primary else {
                        break;
                    };
                    if outcome.requests == requests {
                        break;
                    }
                    let len = 1 + load.next_u64() % LARGEST_BODY;
                    let body = &mut body[..len as usize];
                    body.fill(load.next_u64() as u8);
                    let number = u32::try_from(outcome.requests + 1).expect("fits");
                    let header = request(cluster, group, number, body);
                    let replica = group_replicas[p].as_mut().expect("alive");
                    if replica.request(&mut nodes[p], &header, body).is_err() {
                        break;
                    }
                    outcome.requests += 1;
                }
            }
            Event::Wake => {
                if wake == Some(sim.now()) {
                    wake = None;
                }
            }
        }
    }
    outcome.trace = sim.trace();
    outcome.firings = firings.next_u64();
    if let Some((r, _)) = plan.lag
        && let Some((target, armed)) = adopt_pending
    {
        // Kept down.
        nodes[r].disk.set_faults(storage::Faults::default());
        let views = durable_views(&mut nodes[r].disk, identity(r as u8), pool);
        settled(&mut outcome, views.is_ok_and(|(.., c)| c >= target), armed);
    }
    let live = || (0..n).filter(|&i| faults.cut_off & 1 << i == 0);
    outcome.live = live().filter(|&i| group_replicas[i].is_some()).count();
    outcome.up = group_replicas.iter().map(Option::is_some).collect();
    outcome.asking = (0..n)
        .map(|i| {
            let alive = faults.cut_off & 1 << i == 0;
            alive && (group_replicas[i].as_ref()).is_some_and(|r| r.syncing() && !r.fetching())
        })
        .collect();
    outcome.naming = live()
        .filter(|&i| (group_replicas[i].as_ref()).is_some_and(|r| !r.syncing() || r.fetching()))
        .count();
    outcome.certain = live()
        .filter(|&i| {
            group_replicas[i]
                .as_ref()
                .is_some_and(|r| r.status() != Status::RecoveringHead)
        })
        .count();
    outcome.incomplete = complete(&group_replicas, faults).err();
    if outcome.incomplete.is_some() {
        outcome.unrepairable = unrepairable(&group_replicas, &nodes, &watch.committed, faults);
    }
    outcome.stuck = outcome.unrepairable.filter(|&op| {
        let live: Vec<_> = live().filter_map(|i| group_replicas[i].as_ref()).collect();
        // A copy a replica kept past its log, after a restart with an
        // uncertain head, repairs the op after all.
        let kept = live.iter().any(|r| {
            live.iter()
                .filter_map(|s| s.prepare_header(op))
                .any(|h| r.keeps(op, h.checksum.get()))
        });
        // A replica nacks the op if its do_view_change would; one whose head
        // is uncertain sends none.
        // The prepare committed at the op, else the one a live replica's log
        // names, by its prepare or its header alone; with neither, a header
        // of it, which no live log holds, is nacked.
        let committed = watch.committed.range((op, 0)..=(op, u128::MAX)).next();
        let checksum = (committed.map(|(&(_, c), _)| c))
            .or_else(|| {
                live.iter()
                    .find_map(|r| r.log_header(op))
                    .map(|h| h.checksum.get())
            })
            .unwrap_or(0);
        let nackers = live
            .iter()
            .filter(|r| r.status() != Status::RecoveringHead && r.nacks(op, checksum))
            .count();
        !kept && nackers < n - n.div_ceil(2) + 1
    });
    for (i, replica) in group_replicas.iter().enumerate() {
        if let Some(replica) = replica {
            take(i, replica, &mut outcome);
        }
    }
    if faults.grid {
        // How each live replica holds `reference` on its disk.
        let copies = |reference: Reference| -> Vec<Held> {
            let mut bytes = vec![0; BLOCK_SIZE];
            let offset = (reference.address - 1) * BLOCK_SIZE as u64;
            live()
                .filter_map(|j| group_replicas[j].as_ref().map(|r| (j, r.state_machine())))
                .map(|(j, recorder)| {
                    if !recorder.blocks.iter().any(|&(_, r, _)| r == reference) {
                        return Held::Absent;
                    }
                    let disk = &nodes[j].disk;
                    disk.peek(Zone::Grid, offset, &mut bytes);
                    let replica = group_replicas[j].as_ref().expect("live");
                    held(
                        recorder.holds(reference, &bytes),
                        disk.damaged(Zone::Grid, offset, BLOCK_SIZE as u64),
                        replica.unfetched(reference),
                    )
                })
                .collect()
        };
        for i in live().filter(|&i| group_replicas[i].is_some()) {
            let replica = group_replicas[i].as_ref().expect("alive");
            let skip = unservable(&outcome, i);
            if let Some(&(reference, _, issued)) = reads[i].first()
                && outcome.unread.is_none()
                && !skip
            {
                let copies = copies(reference);
                outcome.unread = Some(format!(
                    "replica {i} did not finish a read of block {} (issued {issued}; {}; live \
                     copies {copies:?})",
                    reference.address,
                    replica.grid_state()
                ));
                outcome.unread_excused = beyond_repair(&copies);
            }
            let mut bytes = vec![0; BLOCK_SIZE];
            for &(_, reference, _) in &replica.state_machine().blocks {
                let offset = (reference.address - 1) * BLOCK_SIZE as u64;
                nodes[i].disk.peek(Zone::Grid, offset, &mut bytes);
                // One that is not excused is the one reported.
                let reported = outcome.grid_damaged.is_some() && !outcome.damaged_excused;
                let holds = replica.state_machine().holds(reference, &bytes);
                if skip || reported || !grid_reports(holds, replica.unfetched(reference)) {
                    continue;
                }
                let copies = copies(reference);
                outcome.grid_damaged = Some(format!(
                    "replica {i}'s grid does not hold block {} as written (live copies \
                     {copies:?})",
                    reference.address
                ));
                outcome.damaged_excused = beyond_repair(&copies);
            }
            // A tour that waits on a block no live replica holds intact
            // never ends, so the fetching replica never completes its log.
            outcome.fetch_blocked |= replica.fetching()
                && (replica.state_machine().blocks.iter()).any(|&(_, reference, _)| {
                    replica.unfetched(reference) && beyond_repair(&copies(reference))
                });
        }
    }
    // Invariant 2: the primary of the latest view in status normal holds
    // every op committed in its view or an earlier one.
    let primary = group_replicas
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.as_ref().map(|r| (i, r)))
        .filter(|(i, r)| r.status() == Status::Normal && r.view() as usize % n == *i)
        .max_by_key(|(_, r)| r.view());
    if let Some((p, primary)) = primary
        && let Some(broken) = watch.lacks(p, primary)
    {
        outcome.broken.get_or_insert(broken);
    }
    outcome
}

/// Records the grid of each replica that wrote a block since the last
/// look, with its scrubber's place, by the number of blocks it wrote: the
/// disk then holds those blocks, as the next one's write is still in flight
/// or not yet asked for. Once every replica has recorded the same number,
/// their grids must be byte-identical (invariant 3), wherever their
/// scrubbers were.
fn grid_checkpoint(
    replicas: &[Option<Replica<'_, Recorder>>],
    nodes: &[Node],
    seen: &mut [BTreeMap<usize, (u128, u64)>],
    outcome: &mut Outcome,
) {
    for (i, replica) in replicas.iter().enumerate() {
        let Some(replica) = replica else { continue };
        let blocks = replica.state_machine().blocks.len();
        // A syncing replica's state names blocks it is still fetching.
        if blocks > 0 && !seen[i].contains_key(&blocks) && !replica.syncing() {
            let grid = nodes[i].disk.zone_hash(Zone::Grid);
            seen[i].insert(blocks, (grid, replica.scrub_position()));
            if let Some(at) = seen
                .iter()
                .map(|s| s.get(&blocks))
                .collect::<Option<Vec<_>>>()
            {
                outcome.checkpoints += 1;
                if at.iter().any(|&&(grid, _)| grid != at[0].0) {
                    outcome.broken.get_or_insert(format!(
                        "the replicas' grids differ once each wrote {blocks} blocks"
                    ));
                }
                outcome.positions_differ += u64::from(at.iter().any(|&&(_, p)| p != at[0].1));
            }
        }
    }
}

/// A lying peer's rewrite of a message: a sync_checkpoint names a
/// checkpoint one interval past the one it holds, with its header sealed
/// again, and another manifest root.
fn lie(bytes: &mut [u8]) {
    let (head, body) = bytes.split_at_mut(HEADER);
    let mut header = *Header::decode(head).expect("a message received whole");
    if header.command() != Some(Command::SyncCheckpoint) {
        return;
    }
    let mut checkpoint = *Header::decode(&body[..HEADER]).expect("a checkpoint header");
    let op = checkpoint.op.get() + FORMAT.checkpoint_interval_ops;
    checkpoint.op = op.into();
    checkpoint.seal(&[]);
    body[..HEADER].copy_from_slice(checkpoint.as_bytes());
    body[HEADER] ^= 1; // The manifest's address.
    header.op = op.into();
    header.seal(body);
    head.copy_from_slice(header.as_bytes());
}

/// Bytes of a message header.
const HEADER: usize = FORMAT.header_size as usize;

/// What a replica's grid holds at a checkpoint: the checkpoint op's header
/// checksum, the root block, and each block the state names, with a hash
/// of its bytes on disk, or `None` where an injected fault damaged it.
#[derive(PartialEq, Eq)]
struct Snapshot {
    header: u128,
    root: Reference,
    blocks: Vec<(Reference, Option<u128>)>,
}

/// The storage convergence checker (document 06): at every checkpoint,
/// all replicas of the group that reached it have the same superblock
/// roots and byte-identical grids, compared block by block over every
/// block the state names, except those an injected fault damaged that
/// repair has not yet written back.
struct Converge {
    first: BTreeMap<u64, (usize, Snapshot)>,
    looked: Vec<u64>,
}

impl Converge {
    /// Records each replica that reached a new checkpoint, and is not
    /// fetching it, and compares it with the first to reach that one.
    fn check(
        &mut self,
        replicas: &[Option<Replica<'_, Recorder>>],
        nodes: &[Node],
        outcome: &mut Outcome,
    ) {
        for (i, replica) in replicas.iter().enumerate() {
            let Some(replica) = replica else { continue };
            let Some((header, roots)) = replica.checkpoint() else {
                continue;
            };
            let op = header.op.get();
            // An opening replica has not loaded its checkpoint yet.
            if op <= self.looked[i] || replica.syncing() || replica.opening() {
                continue;
            }
            self.looked[i] = op;
            let disk = &nodes[i].disk;
            let mut bytes = vec![0; BLOCK_SIZE];
            let blocks = (replica.state_machine().blocks.iter())
                .filter(|&&(at, ..)| at <= op)
                .map(|&(_, reference, _)| {
                    let offset = (reference.address - 1) * BLOCK_SIZE as u64;
                    disk.peek(Zone::Grid, offset, &mut bytes);
                    let damaged = disk.damaged(Zone::Grid, offset, BLOCK_SIZE as u64);
                    (reference, (!damaged).then(|| checksum(&bytes)))
                })
                .collect();
            let snapshot = Snapshot {
                header: header.checksum.get(),
                root: roots.manifest,
                blocks,
            };
            outcome.converged += 1;
            let Some((j, first)) = self.first.get(&op) else {
                self.first.insert(op, (i, snapshot));
                continue;
            };
            let differs = (first.blocks.iter().zip(&snapshot.blocks))
                .position(|(a, b)| a.0 != b.0 || a.1.is_some() && b.1.is_some() && a.1 != b.1);
            let what = if first.header != snapshot.header {
                "the checkpoint op's header".to_string()
            } else if first.root != snapshot.root {
                "the root block".to_string()
            } else if first.blocks.len() != snapshot.blocks.len() {
                format!(
                    "{} blocks, not {}",
                    snapshot.blocks.len(),
                    first.blocks.len()
                )
            } else if let Some(k) = differs {
                format!("block {} (address {})", k, snapshot.blocks[k].0.address)
            } else {
                continue;
            };
            outcome.broken.get_or_insert(format!(
                "storage convergence: replica {i}'s checkpoint {op} differs from replica {j}'s \
                 in {what}"
            ));
        }
    }
}

/// Starts or ends the fault of one replica, at the ticks `lone` names.
fn lone_fault(
    lone: Lone,
    now: u64,
    nodes: &mut [Node],
    fabric: &Fabric,
    faults: Faults,
    log: &mut Log,
) {
    let (r, process) = (
        lone.replica,
        node::Faults {
            crash: faults.crash,
            ..node::Faults::default()
        },
    );
    let others = (0..nodes.len()).filter(|&j| j != r).map(|j| Peer(j as u64));
    if now == lone.at {
        log.push(now, LogEvent::Note("lone fault", r as u64));
        match lone.fault {
            LoneFault::Slow(busy) => nodes[r].set_faults(node::Faults {
                slow: busy,
                ..process
            }),
            LoneFault::Pause => nodes[r].pause(lone.length),
            LoneFault::Partition { inbound, outbound } => {
                for other in others {
                    if inbound {
                        fabric.block(other, Peer(r as u64));
                    }
                    if outbound {
                        fabric.block(Peer(r as u64), other);
                    }
                }
            }
            LoneFault::Crash => nodes[r].crash(),
        }
    } else if now == lone.at + lone.length && lone.fault != LoneFault::Crash {
        log.push(now, LogEvent::Note("lone fault ends", r as u64));
        match lone.fault {
            LoneFault::Slow(_) => nodes[r].set_faults(process),
            LoneFault::Partition { .. } => fabric.set_faults(faults.network),
            LoneFault::Pause | LoneFault::Crash => {}
        }
    }
}

/// Whether the logs of the live replicas, if a view-change quorum of them,
/// are complete and identical: status normal in one view, the same head op
/// and checksum, every op held and executed, and no slot known damaged.
/// Otherwise, what each live replica holds.
fn complete(replicas: &[Option<Replica<'_, Recorder>>], faults: Faults) -> Result<(), String> {
    let live: Vec<(usize, &Replica<'_, Recorder>)> = replicas
        .iter()
        .enumerate()
        .filter(|(i, _)| faults.cut_off & 1 << i == 0)
        .filter_map(|(i, r)| r.as_ref().map(|r| (i, r)))
        .collect();
    let state = |r: &Replica<'_, Recorder>| {
        let checksum = r.prepare_header(r.op()).map(|h| h.checksum.get());
        (r.status() == Status::Normal, r.view(), r.op(), checksum)
    };
    let Some(&(_, first)) = live.first() else {
        return Ok(());
    };
    let whole = |r: &Replica<'_, Recorder>| {
        state(r) == state(first)
            && r.status() == Status::Normal
            && r.log_head() == r.op()
            && r.commit_min() == r.op()
            && r.faulty() == 0
            && !r.syncing()
    };
    if live.len() < replicas.len() / 2 + 1 || live.iter().all(|(_, r)| whole(r)) {
        return Ok(());
    }
    Err(live
        .iter()
        .map(|(i, r)| {
            format!(
                "replica {i}: {:?} in view {}, head {}, op {}, executed {}, {} damaged, \
                 checkpoint {}, syncing {}",
                r.status(),
                r.view(),
                r.log_head(),
                r.op(),
                r.commit_min(),
                r.faulty(),
                r.checkpoint_op(),
                r.syncing()
            )
        })
        .collect::<Vec<_>>()
        .join("; "))
}

/// An op that a live replica lacks, up to the highest head a live log
/// names (`Replica::log_head`), an op named by headers alone included, or
/// holds damaged, and that no other live replica holds undamaged. A replica
/// within a WAL of the head repairs every op after its log, in order, so the
/// first op no peer holds is the one it stops at; one further behind syncs
/// instead, which the sync checks see to. A peer holds an op before the
/// checkpoint its log starts from only as its WAL kept it: the committed
/// prepare (`committed`), in a slot no injected fault touched.
fn unrepairable(
    replicas: &[Option<Replica<'_, Recorder>>],
    nodes: &[Node],
    committed: &BTreeMap<(u64, u128), u32>,
    faults: Faults,
) -> Option<u64> {
    let live: Vec<(usize, &Replica<'_, Recorder>)> = replicas
        .iter()
        .enumerate()
        .filter(|(i, _)| faults.cut_off & 1 << i == 0)
        .filter_map(|(i, r)| Some((i, r.as_ref()?)))
        .collect();
    let head = live.iter().map(|(_, r)| r.log_head()).max()?;
    // shortcut: checks only op's own WAL copy, not the header chain from it up to replica q's
    // checkpoint that request_headers needs, so a broken chain is reported as a stall rather
    // than excused (stricter, never hiding one); check the chain if such a seed turns up.
    let kept = |q: usize, r: &Replica<'_, Recorder>, op: u64| {
        let Some((&(_, checksum), _)) = committed.range((op, 0)..=(op, u128::MAX)).next() else {
            return false;
        };
        r.wal_header(op).is_some_and(|h| {
            let offset = op % FORMAT.wal_slot_count * FORMAT.message_size_max;
            let len = u64::from(h.size.get());
            h.checksum.get() == checksum && !nodes[q].disk.damaged(Zone::WalPrepares, offset, len)
        })
    };
    let intact = |op: u64, other: usize| {
        live.iter().any(|&(q, r)| {
            let before = op <= r.checkpoint_op() && r.prepare_header(op).is_none();
            q != other
                && if before {
                    kept(q, r, op)
                } else {
                    r.op() >= op && !r.damaged(op)
                }
        })
    };
    live.iter().find_map(|&(i, r)| {
        let repairs = head <= r.op() + FORMAT.wal_slot_count;
        let lacks = repairs
            .then(|| (r.op() + 1..=head).find(|&op| !intact(op, i)))
            .flatten();
        let damaged = (1..=r.op()).find(|&op| r.damaged(op) && !intact(op, i));
        lacks.or(damaged)
    })
}

/// Copies what the outcome reports of replica `i`.
fn take(i: usize, replica: &Replica<'_, Recorder>, outcome: &mut Outcome) {
    outcome.executed[i] = replica.state_machine().digests.clone();
    outcome.commits[i] = replica.received(Command::Commit);
    outcome.gaps += replica.gaps();
    outcome.truncated += replica.truncations();
    outcome.repairs += replica.repairs();
    outcome.repaired += replica.repaired();
    outcome.nacks += replica.nacks_sent();
    outcome.unavailable += replica.unavailable();
    outcome.view_max = outcome.view_max.max(replica.view());
    outcome.grid_repaired += replica.grid_repaired();
    outcome.refused += replica.refused();
    outcome.grid_refused += replica.grid_refused();
    outcome.grid_unrepairable += replica.grid_unrepairable();
    outcome.scrub_found += replica.scrub_found();
    outcome.scrub_cycles += replica.scrub_cycles();
    let (syncs, adopted) = replica.syncs();
    outcome.syncs += syncs;
    outcome.adopted += adopted;
    outcome.sync_answers += replica.received(Command::SyncCheckpoint);
    outcome.checkpoint_ops[i] = replica.checkpoint_op();
    let head = replica.prepare_header(replica.op());
    outcome.heads[i] = head.map_or(0, |h| h.checksum.get());
    if i == 0 {
        outcome.busy = replica.busy();
        outcome.primary_prepares = replica.sent(Command::Prepare);
    }
}

/// Replica `i` crashed: its process is dropped, and its disk must hold
/// every op it acknowledged or counted as durable, and the view and
/// log_view its messages stood on. Returns the head of its WAL, and
/// whether it may restart: not when its WAL lost an op it acknowledged and
/// its head looks certain, which only a fault of its header ring does.
#[allow(clippy::too_many_arguments, reason = "the checker's inputs")]
fn crashed(
    i: usize,
    replica: Replica<'_, Recorder>,
    node: &mut Node,
    outcome: &mut Outcome,
    pool: &MessagePool,
    identity: Identity,
    header_faults: bool,
    storage_faults: storage::Faults,
) -> (u64, bool) {
    take(i, &replica, outcome);
    outcome.crashed.push(i);
    let claimed = replica.acknowledged().max(replica.durable());
    let (sent_view, sent_log_view) = replica.sent_views();
    drop(replica);
    // The checker reads the disk as it is, with no fault of its own.
    node.disk.set_faults(storage::Faults::default());
    let (head, uncertain) = recovered_head(&mut node.disk, pool);
    let views = durable_views(&mut node.disk, identity, pool);
    node.disk.set_faults(storage_faults);
    // The ops up to the durable checkpoint are in it, not in the WAL.
    let checkpoint = views.as_ref().map_or(0, |&(.., checkpoint)| checkpoint);
    let lost = head.max(checkpoint) < claimed && !uncertain;
    if header_faults {
        outcome.unchecked_crashes += 1;
    } else if lost && outcome.lost.is_none() {
        outcome.lost = Some(format!(
            "replica {i} acknowledged op {claimed}, but its WAL holds ops up to {head} after its crash"
        ));
    }
    let broken = match views {
        Err(error) => Some(format!("replica {i}'s superblock does not open: {error:?}")),
        Ok((view, log_view, ..)) if view < sent_view || log_view < sent_log_view => Some(format!(
            "replica {i} sent messages of view {sent_view} and log_view {sent_log_view}, \
             but its superblock holds {view} and {log_view} after its crash"
        )),
        Ok(_) => None,
    };
    if let Some(broken) = broken {
        outcome.broken.get_or_insert(broken);
    }
    (head, !lost)
}

/// Damages the WAL on `disk` of a replica whose head is op `head`: a bit
/// of the header ring's entry of that op, or of its prepare's header.
fn damage_head(disk: &mut Disk, head: u64, entry: bool) {
    let slot = head % FORMAT.wal_slot_count;
    match entry {
        true => disk.damage(Zone::WalHeaders, slot * FORMAT.header_size + 40),
        false => disk.damage(Zone::WalPrepares, slot * FORMAT.message_size_max + 40),
    }
}

/// How a replica that crashed while it adopted a checkpoint went on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AfterCrash {
    /// It was not restarted.
    KeptDown,
    /// It restarted from its old state, and syncs again.
    RestartedSync,
    /// It restarted from the adopted checkpoint, and fetches its blocks.
    ResumedFetch,
}

/// A crash of the lagging replica while it adopted a checkpoint, `armed`
/// or not, settled: the checkpoint was `durable` on its disk or not.
fn settled(outcome: &mut Outcome, durable: bool, armed: bool) {
    outcome.adopted += u64::from(durable);
    if armed {
        outcome.adopt_crash = Some((durable, AfterCrash::KeptDown));
    }
}

/// Rounds of the event loops at one virtual time after which a run is hung:
/// far more than the completions any instant brings.
const ROUNDS_MAX: u64 = 100_000;

/// Storage write and fsync boundaries of a superblock update: a write and
/// an fsync of each of the four copies, each submitted and completed.
const ADOPT_BOUNDARIES: u64 = 16;

/// How a live replica holds a block on its disk at the end of a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Held {
    /// Its state names no such block: it holds no state at that
    /// checkpoint, as a replica that lags past the WALs and has not synced;
    /// or its sync has still to fetch it.
    Absent,
    /// As written.
    Intact,
    /// Not as written, in sectors an injected fault corrupted.
    Damaged,
    /// Not as written, where no injected fault reached: a bug.
    Wrong,
}

/// How a replica whose state names a block holds it: its bytes `intact`,
/// in sectors a fault `damaged`, or `unfetched` by its sync
/// (`Replica::unfetched`). One its sync went past, with bytes no fault
/// explains, is a bug however the replica syncs.
pub fn held(intact: bool, damaged: bool, unfetched: bool) -> Held {
    match (intact, damaged, unfetched) {
        (true, _, _) => Held::Intact,
        (_, true, _) => Held::Damaged,
        (_, _, true) => Held::Absent,
        _ => Held::Wrong,
    }
}

/// Whether a replica's grid check reports a block: it does not hold it as
/// written, and it is not one its sync has still to fetch
/// (`Replica::unfetched`, the tour's own state), whose fetch the
/// completeness check covers instead, damaged or not. A block the tour went
/// past is reported however it is missing or wrong.
pub fn grid_reports(holds: bool, unfetched: bool) -> bool {
    !holds && !unfetched
}

/// Whether a block that a read did not finish, or that a replica's grid
/// does not hold as written, was beyond repair, given how each live replica
/// holds it: none holds it intact, and none holds bytes no injected fault
/// explains. Its only intact copy is then on a replica that is down; a
/// replica that lags past the WALs holds none of the state, so the bound of
/// crate::storage no longer leaves a live copy.
pub fn beyond_repair(copies: &[Held]) -> bool {
    copies
        .iter()
        .all(|c| matches!(c, Held::Absent | Held::Damaged))
}

/// Whether a live replica was still asking for a checkpoint to sync to at
/// the end with fewer than a replication quorum of the other replicas
/// alive that name one, or will once their fetch ends ([`Outcome::naming`]):
/// it adopts a checkpoint only once that many peers named it (document 02
/// section 5; document 02a, C6: one peer alone is never enough), and a
/// replica asking itself names none, so its log cannot be completed. One that loads a checkpoint needs any one peer per
/// block, and is not excused.
pub fn sync_without_quorum(outcome: &Outcome) -> bool {
    let n = outcome.executed.len();
    outcome.asking.iter().any(|&s| s) && outcome.naming < n.div_ceil(2)
}

/// Whether replica `i`'s grid checks are skipped: it asks for a checkpoint
/// that no quorum of peers names, so serves no reads and holds no blocks.
/// A fetching replica reads from its peers, and keeps them.
pub fn unservable(outcome: &Outcome, i: usize) -> bool {
    outcome.asking[i] && sync_without_quorum(outcome)
}

/// The checker's verdict on a run with `faults`: `None` if it holds.
pub fn violation(outcome: &Outcome, faults: Faults) -> Option<String> {
    if let Some(lost) = &outcome.lost {
        return Some(lost.clone());
    }
    if let Some(broken) = &outcome.broken {
        return Some(broken.clone());
    }
    let longest = outcome.executed.iter().max_by_key(|e| e.len())?;
    for (r, executed) in outcome.executed.iter().enumerate() {
        if let Some(op) = (0..executed.len()).find(|&k| executed[k] != longest[k]) {
            return Some(format!(
                "replica {r} executed another op {} than another replica",
                op + 1
            ));
        }
    }
    let quorum = outcome.executed.len() / 2 + 1;
    // A peer gives a block only once it has executed as far as the asker,
    // which no replica stuck before an unrepairable op does.
    let unread = outcome.unread.as_ref().filter(|_| !outcome.unread_excused);
    let damaged = (outcome.grid_damaged.as_ref()).filter(|_| !outcome.damaged_excused);
    if outcome.live >= quorum
        && outcome.unrepairable.is_none()
        && let Some(grid) = unread.or(damaged)
    {
        return Some(grid.clone());
    }
    if faults.active() {
        let live = outcome.live;
        if live < quorum || outcome.certain < quorum {
            return None;
        }
        if outcome.recovered.is_none_or(|at| at > RECOVERY) && outcome.stuck.is_none() {
            return Some(format!(
                "with {live} replicas alive, the group was not back in status normal within \
                 {} ms of the faults stopping",
                RECOVERY / MILLISECOND
            ));
        }
        let excluded =
            outcome.unrepairable.is_some() || sync_without_quorum(outcome) || outcome.fetch_blocked;
        return (!excluded && outcome.complete.is_none_or(|at| at > COMPLETE)).then(|| {
            format!(
                "with {live} replicas alive, the logs were not complete and identical within {} ms \
                 of the faults stopping: {}",
                COMPLETE / MILLISECOND,
                outcome
                    .incomplete
                    .as_deref()
                    .unwrap_or("complete only later")
            )
        });
    }
    if !faults.none() {
        return None;
    }
    if let Some((replica, at)) = outcome.left_normal {
        return Some(format!("replica {replica} left status normal at {at} ns"));
    }
    let primary = 0;
    for (r, fired) in outcome.fired.iter().enumerate() {
        if fired[1] > 0 {
            return Some(format!(
                "replica {r}'s suspicion timeout fired {} times",
                fired[1]
            ));
        }
        if r != primary && outcome.commits[r] == 0 {
            return Some(format!("replica {r} never heard the primary"));
        }
        let executed = outcome.executed[r].len() as u64;
        if executed != REQUESTS {
            return Some(format!(
                "replica {r} executed {executed} of {REQUESTS} requests"
            ));
        }
    }
    // Ring replication: the primary sends each prepare to one replica,
    // unless a backup refused one for lack of room: then repair and the
    // fallback send it again (T2.2.2's backpressure).
    let sent = outcome.primary_prepares;
    if !faults.direct && outcome.refused == 0 && sent != outcome.prepared[primary] {
        return Some(format!(
            "the primary sent {sent} prepares for the {} ops it prepared",
            outcome.prepared[primary]
        ));
    }
    let heartbeats = outcome.fired[primary][0];
    (heartbeats < DURATION / MILLISECOND / 20)
        .then(|| format!("the primary sent only {heartbeats} heartbeats"))
}

/// The cluster and group ids a seed runs with, from their own generator.
pub fn ids(seed: u64) -> (u128, u32) {
    let mut random = SplitMix64(seed ^ 0x5245_504c_4943_4100);
    let cluster = u128::from(random.next_u64()) << 64 | u128::from(random.next_u64());
    (cluster, random.next_u64() as u32)
}

/// The runs of a seed: groups of 3 and 5 with no fault and with message
/// faults, a group of 3 with crashes, and groups of 3 and 5 with network
/// faults, partitions and crashes, without and with WAL faults.
pub const RUNS: [(u8, Faults, &str); 9] = [
    (3, Faults::NONE, "no faults"),
    (5, Faults::NONE, "no faults"),
    (3, Faults::MESSAGES, "message faults"),
    (5, Faults::MESSAGES, "message faults"),
    (3, Faults::CRASHES, "crashes"),
    (3, Faults::NETWORK_CRASHES, "network faults and crashes"),
    (5, Faults::NETWORK_CRASHES, "network faults and crashes"),
    (
        3,
        Faults::WAL_NETWORK_CRASHES,
        "WAL faults, network faults and crashes",
    ),
    (
        5,
        Faults::WAL_NETWORK_CRASHES,
        "WAL faults, network faults and crashes",
    ),
];

const CHECKER: &str = "replica: normal operation, view change and repair (invariants 1, 2, 3 and 6, \
     durable views, recovery, complete logs)";

pub const SCENARIO: Scenario = Scenario {
    name: "replica",
    pool: POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        format!(
            "cluster {cluster:#x}, group {group}; 3 and 5 replicas with no faults, \
             3 and 5 with message faults, 3 with crashes, 3 and 5 with network faults \
             and crashes, 3 and 5 with WAL faults, network faults and crashes"
        )
    },
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        for (replicas, faults, name) in RUNS {
            log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
            let outcome = run(seed, replicas, cluster, group, faults, pool, log);
            if let Some(message) = violation(&outcome, faults) {
                return Err(Failure {
                    checker: CHECKER,
                    message: format!("{replicas} replicas, {name}: {message}"),
                });
            }
        }
        Ok(())
    },
};
