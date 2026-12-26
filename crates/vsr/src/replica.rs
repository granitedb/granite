//! The replica (document 02 sections 1 to 5): its state, the dispatch of
//! received messages by command with the statuses that accept each, its
//! timeouts, its connections to the other replicas, normal operation, view
//! change and WAL repair.
//!
//! A replica is a [`Tasks`] of the shard's event loop and reaches the
//! outside world only through the [`Io`] it is handed.
//!
//! Normal operation (section 3):
//! - The primary takes a request into a bounded queue, or refuses it with
//!   [`Busy`]. While fewer than `FORMAT.pipeline_depth` prepares are
//!   uncommitted and its clock is synchronised, it turns the oldest queued
//!   request into the next prepare (op, timestamp, and the parent checksum
//!   that chains it to the previous one), and hands it to its WAL and to
//!   the next replica of the ring at once.
//! - Ring replication: the ring of a view starts at its primary and goes
//!   up by replica index, wrapping around, to the last backup before the
//!   primary. A backup in status normal hands each prepare of its primary
//!   that it did not hold, other than an answer to its own repair, to the
//!   next replica of the ring, taken or not.
//!   A prepare that fewer backups than a replication quorum less one (the
//!   primary) acknowledged [`RING_FALLBACK_TICKS`] ticks after it was
//!   prepared, and not committed, goes from the primary directly to each
//!   backup that has not acknowledged it. Ring replication changes no quorum: it is transport
//!   only. Without it ([`Replica::set_ring`]), the primary sends each
//!   prepare to every backup.
//! - A backup accepts a prepare, in status normal, only if it is the next op
//!   and its parent is the checksum of the backup's last prepare, and it
//!   comes from the primary of its view or is the one the log installed with
//!   its view names. It writes it to its WAL and sends prepare_ok once the
//!   WAL reports it durable (invariant 6). A prepare beyond the next op, or
//!   one that does not extend the chain, is never written; repair brings
//!   what is missing.
//! - The primary commits an op once a replication quorum, its own durable
//!   write included, holds it, in op order; it then executes it and replies
//!   to the client on the connection the request came on.
//! - A backup learns commit_max from each prepare and commit of the primary
//!   and executes, in op order, every committed op it holds.
//! - On its heartbeat the primary sends commit_max, and sends each
//!   uncommitted prepare again to every backup that has not acknowledged it
//!   and has nothing queued still on its way; in ring replication, only a
//!   prepare past its fallback.
//!
//! Clocks and timestamps (section 6): every replica pings the others, and
//! [`Clock`] finds from the pongs the interval of wall-clock offsets a
//! replication quorum of clocks agree on. The primary assigns a prepare the
//! timestamp `max(previous timestamp + previous batch size, synchronised
//! clock, floor)`, and none while its clock is not synchronised. A primary
//! whose clock is outside the interval also stops its heartbeat, so that the
//! backups suspect it and change the view. A backup takes the timestamp from
//! the prepare; execution asserts invariant 5.
//!
//! Both roles keep their prepares in memory, from the oldest not yet both
//! executed and handed to the WAL to the newest; a prepare's op is at most
//! `pipeline_depth` past the commit_max it carries, so that is at most
//! `pipeline_depth` prepares. Older headers come from the WAL.
//!
//! View change (section 4), as the actions of `models/vsr` name its steps:
//! - Vote: a backup whose suspicion timeout fires, or a replica whose view
//!   change does not complete before that timeout, sends start_view_change
//!   for the next view, and keeps its view and status. A voter that sees a
//!   vote for a later view votes for that one. Hearing the primary ends the
//!   vote and forgets the votes heard.
//! - JoinView: on a view-change quorum of votes for a view, a
//!   do_view_change or start_view of a later view, or a vote for a view two
//!   or more past its own (whose previous view a quorum joined), the replica
//!   takes the view. The last one keeps a group from waiting forever when
//!   the replicas of a new view whose primary is down vote for the next one,
//!   while a primary of the old view still reaches some backups and keeps
//!   them from voting. The replica takes status view_change, makes the view
//!   durable in the superblock, and only then sends do_view_change to the
//!   new primary, again on each
//!   heartbeat: its log_view, the head of its log, commit_max, the highest op
//!   durable in its WAL, the headers of the last [`VIEW_HEADERS`] ops of its
//!   log, and which of their slots are faulty.
//! - InstallLog and Truncate: the new primary, with a view-change quorum of
//!   do_view_change messages, its own among them, takes the log of the one
//!   with the highest (log_view, op). It keeps its own ops that agree with
//!   that log. If the log goes on past them, the next op must have a nack
//!   quorum: a do_view_change nacks a prepare when its log ends before it,
//!   holds another prepare there, holds the header but never wrote the
//!   prepare, or holds it not yet durably; a faulty slot, written but
//!   unreadable, never nacks. Then that
//!   op and every later one are truncated. Otherwise the view change waits
//!   for repair to bring the prepare, after the primary drops its own ops
//!   that disagree with the log; a prepare no one can provide, which may
//!   have committed, blocks the view change. The primary never installs a
//!   log whose prepares it does not hold. It makes the view, log_view and
//!   the installed log's headers durable together.
//! - StartView: once they are durable, it takes status normal, sends
//!   start_view with the headers of its last ops, and commits the kept
//!   suffix in its view from the prepare_oks of that view.
//! - ReceiveStartView: a replica adopts a start_view of a later view, or of
//!   its view while in view_change, once it can check its own log against
//!   the headers, repair bringing the headers before them if needed: it
//!   keeps its ops that agree and truncates the rest, makes the
//!   view, log_view and headers durable, then takes status normal and
//!   acknowledges every durable uncommitted op it holds. The primary
//!   re-replicates the rest on its heartbeat.
//! - ResendStartView: a replica that sees a prepare or commit of a later
//!   view, or of its view while still in view_change, asks that view's
//!   primary with request_start_view.
//!
//! Repair (section 5), as `Repair` in the model: a replica repairs toward a
//! log whose end it knows, by the hash chain. A new primary repairs toward
//! the log it installs, a replica adopting a start_view toward its log, and
//! a backup in status normal toward its primary's log, whose last headers it
//! asks for with request_start_view when it sees a prepare or commit beyond
//! its own log. Headers come first, asked for back from the first one known
//! and taken only if they chain to it; then each prepare in op order, by
//! (op, checksum). A replica answers from memory or by reading its WAL; a
//! read that finds the slot damaged marks it faulty, and the replica then
//! repairs it from a peer and writes it back. A replica in the view change of
//! a new primary nacks a prepare it certainly never acknowledged; a faulty
//! slot never answers, so never nacks. An op older than the WAL is answered
//! "not available". Repair runs in `Class::Repair` with one request in
//! flight, resent to the next peer after a heartbeat interval.
//!
//! Grid repair and the scrubber (section 5) are in the `grid` module: the
//! replica owns the grid, the state machine writes its blocks through it,
//! and a read that fails waits for a peer's copy.
//!
//! The view and log_view of every message a replica sends are durable in
//! its superblock (an assertion in `Replica::send`). Ops the replica drops
//! from its log, or from the log it installs, are kept for the simulator's
//! checker; see [`Replica::truncated`].
//!
//! Connections: a replica connects to every other replica and sends only on
//! those connections, and receives only on the connections others open to
//! it, so it never has to learn who is at the other end of an accepted one.
//! It replies to a client on the accepted connection its request came on.
//! A backup answers a request with the view hint, a pong naming its view,
//! and a replica that starts a view pushes the hint to every client
//! connection that carried a request.

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use granite_base::checksum::checksum;
use granite_base::constants::{FORMAT, PROCESS_CONFIG_DEFAULT};
use granite_base::header::{Command, Error, Header, Operation, VERSION};
use granite_io::event_loop::{Class, Tasks};
use granite_io::message_pool::{Message, MessagePool};
use granite_io::{Completion, Connection, Full, Io, Peer, Tag};
use granite_storage::grid::Reference;
use granite_storage::superblock::{self, Identity, Superblock};
use granite_storage::wal::recovery::{Recovery, Slot};
use granite_storage::wal::{Event, ReadError, Wal};
use zerocopy::{FromZeros, IntoBytes};

use crate::clock::{self, Clock, PING_INTERVAL, Unsynchronized};
use grid::GridRepair;
pub use grid::{GridError, READS_MAX, SCRUB_INTERVAL};

mod grid;
mod sync;
use crate::state_machine::StateMachine;
use crate::timeout::Timeout;

const MILLISECOND: u64 = 1_000_000;
const HEADER: usize = size_of::<Header>();
const SECTOR: usize = FORMAT.sector_size as usize;
/// Prepares in flight at the primary.
const PIPELINE: usize = FORMAT.pipeline_depth as usize;
/// Requests the primary queues while the pipeline is full.
// shortcut: one pipeline's worth; size it by the clients a group serves
// with client sessions (T2.2.9).
const REQUESTS_MAX: usize = PIPELINE;
/// Messages queued per peer, and sends in flight per peer: a pipeline of
/// prepares and their resends, or as many acknowledgements.
const OUTBOX: usize = 2 * PIPELINE;
/// Ticks of the event loop after which the primary of ring replication
/// sends a prepare that the ring did not bring to a replication quorum of
/// backups directly to each backup that has not acknowledged it (document
/// 02 section 3). Counted in ticks, so that the
/// fallback waits at most this many tick periods after the prepare.
// shortcut: two ticks suit the simulator's 1 ms tick and its disk without
// latency; calibrate against the backups' write latency on real hardware.
pub const RING_FALLBACK_TICKS: u32 = 2;

/// Whether a replica replicates by ring (document 02 section 3) unless
/// [`Replica::set_ring`] says otherwise. T2.2.10 makes direct replication
/// the default if, on real hardware, the ring's median commit latency at
/// replication factor 3 is more than 10% above direct replication's.
pub const RING: bool = true;
/// Accepted connections kept per replica of the group: a peer's old
/// connection may linger until its error completes.
const INBOUND_PER_REPLICA: usize = 2;
/// One more than the largest command code, to index counters by command.
const COMMANDS: usize = Command::Vote as usize + 1;
/// Headers of the last ops of a log that do_view_change, start_view and the
/// superblock carry: a pipeline's uncommitted ops with room to spare for a
/// replica that lags. A replica whose own log cannot be checked against
/// them waits for repair (T2.2.4).
pub const VIEW_HEADERS: usize = 8 * PIPELINE;
/// Bytes before the headers in a do_view_change body, each a u64: log_view,
/// the sender's highest durable op, and a bit per header (the first header
/// in bit 0) for a slot whose prepare was written but is unreadable.
const DVC_PREFIX: usize = 24;
const _: () = assert!(VIEW_HEADERS <= 64, "the faulty slots fit a u64");
/// Truncated ops kept for [`Replica::truncated`]: more than two view
/// changes drop.
const TRUNCATED_KEPT: usize = 4 * VIEW_HEADERS;
/// Ops a WAL holds. Repair reaches no further back; a replica that lags
/// more needs state sync.
const SLOTS: u64 = FORMAT.wal_slot_count;
/// Ops between two checkpoints: every replica checkpoints at each multiple
/// of it (document 01 section 7).
const CHECKPOINT_INTERVAL: u64 = FORMAT.checkpoint_interval_ops;
const _: () = assert!(CHECKPOINT_INTERVAL + PIPELINE as u64 <= SLOTS);
/// The body of a sync_checkpoint: the checkpoint op's prepare header, then
/// the manifest, free set and client session table references, each an
/// address and a checksum.
const SYNC_BODY: usize = HEADER + 3 * (8 + CHECKSUM);
/// Headers a replica holds of a log past its own prepares, or of a log it
/// repairs toward: as many as a WAL holds.
const LOG_HEADERS_MAX: usize = SLOTS as usize;
/// Bytes of the checksum in a request_prepare or nack_prepare body.
const CHECKSUM: usize = size_of::<u128>();

/// Replica status (document 02 section 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Normal,
    ViewChange,
    Recovering,
    /// The head of the WAL is uncertain after a fault.
    RecoveringHead,
}

/// Why a received message was dropped before dispatch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Dropped {
    /// The header or body does not check, or the sender's index is not one
    /// of the group's replicas.
    Invalid,
    /// The command code is not a [`Command`].
    UnknownCommand,
    WrongCluster,
    WrongGroup,
    /// The command is not accepted in the replica's status.
    WrongStatus,
    /// A command only clients receive.
    NotForReplica,
}

impl Dropped {
    const ALL: [Dropped; 6] = [
        Dropped::Invalid,
        Dropped::UnknownCommand,
        Dropped::WrongCluster,
        Dropped::WrongGroup,
        Dropped::WrongStatus,
        Dropped::NotForReplica,
    ];
}

/// A request refused because the primary's queue is full, or no buffer is
/// free to hold it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Busy;

/// The statuses that accept `command`, or why every status drops it
/// (document 02 section 2, "Accepted in").
fn accepted(command: Command) -> Result<&'static [Status], Dropped> {
    use Command as C;
    use Status::*;
    Ok(match command {
        C::Reply | C::Eviction => return Err(Dropped::NotForReplica),
        // Only the primary of a normal view takes client and cross-shard
        // work and answers request_start_view; prepare_ok acknowledges a
        // prepare of a normal view. A replica in status normal names its
        // checkpoint to one that syncs.
        C::Request
        | C::PrepareOk
        | C::RequestStartView
        | C::RequestSyncCheckpoint
        | C::Propose
        | C::Vote => &[Normal],
        // A replica syncs from any status in which it learns that it lags
        // further than its peers' WALs reach (document 02 section 5).
        C::SyncCheckpoint => &[Normal, ViewChange, RecoveringHead],
        // A replica in a view change, or restarted as the primary of its
        // view, that sees a prepare or commit of a later view asks for the
        // start_view it missed.
        C::Prepare | C::Commit => &[Normal, ViewChange, Recovering],
        // The new primary repairs its log during the view change. A replica
        // with an uncertain head repairs the headers it checks a start_view
        // against, and answers repair from what it holds, never with a
        // nack: its copy may be the only intact one.
        C::RequestHeaders | C::Headers | C::RequestPrepare => &[Normal, ViewChange, RecoveringHead],
        // Only a new primary collecting its log reads a nack.
        C::NackPrepare => &[ViewChange],
        // A recovering replica votes for the next view (document 02
        // section 5); one with an uncertain head never votes.
        C::StartViewChange | C::DoViewChange => &[Normal, ViewChange, Recovering],
        // A start_view is how a replica with an uncertain head learns it;
        // grid repair and pings do not depend on the log.
        C::StartView | C::RequestBlock | C::Block | C::Ping | C::Pong => {
            &[Normal, ViewChange, Recovering, RecoveringHead]
        }
    })
}

/// Who a replica is and who its peers are.
#[derive(Clone, Debug)]
pub struct Config {
    pub cluster: u128,
    pub group: u32,
    /// This replica's index in the group.
    pub replica: u8,
    /// The node of each replica of the group, by index; its length is the
    /// replica count.
    pub peers: Vec<Peer>,
}

/// Tag kinds, in the high 16 bits of a tag; the argument is below.
const T_CONNECT: u64 = 1; // the replica index
const T_ACCEPT: u64 = 2;
const T_RECV: u64 = 3; // the connection
const T_SEND: u64 = 4; // the replica index
const T_REPLY: u64 = 5; // the connection
const T_WAL: u64 = 6; // the log's tags, from zero
const T_SUPERBLOCK: u64 = 7;
const T_GRID: u64 = 8; // the grid's tags, from zero

fn tag(kind: u64, arg: u64) -> Tag {
    assert!(arg < 1 << 48);
    kind << 48 | arg
}

/// What repair asks a peer for next (document 02 section 5).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Need {
    /// A backup's log falls behind its primary's: the start_view, whose
    /// headers name the primary's last ops.
    StartView,
    /// The headers of ops `first` to `last` of the log repaired toward; the
    /// header after `last` is known, and with it the checksum of `last`.
    Headers { first: u64, last: u64 },
    /// The prepare of op `op` whose header checksum is `checksum`.
    Prepare { op: u64, checksum: u128 },
    /// Every peer's latest checkpoint: the replica syncs.
    SyncCheckpoint,
}

/// Connection to a replica, as the sender of that link.
#[derive(Debug, Default)]
struct Link {
    connection: Option<Connection>,
    connecting: bool,
    /// Sends in flight.
    sending: u32,
    /// Messages not yet sent, oldest first.
    queue: VecDeque<Message>,
}

/// A connection another node opened to this one.
#[derive(Clone, Copy, Debug)]
struct Inbound {
    connection: Connection,
    /// A receive is posted on it.
    posted: bool,
    /// A reply or a view hint is being sent on it.
    sending: bool,
    /// It carried a request: a client's, which receives the view hint.
    client: bool,
}

/// What a restarted replica is loading (document 02 section 5, "Recovery
/// after crash").
enum Opening {
    /// The superblock is being opened.
    Superblock,
    /// The WAL is being recovered.
    Wal(Recovery),
}

/// A prepare this replica holds.
struct Entry {
    op: u64,
    /// The prepare, its header sealed and zeros to the end of its sector.
    message: Message,
    /// At the primary: the replicas known to hold it durably, a bit each.
    acks: u64,
    /// At the primary: the connection the request came on.
    client: Option<Connection>,
    /// At the primary of ring replication: ticks left before it falls back
    /// to sending the prepare directly; zero once it has, and for a prepare
    /// sent to every backup at once.
    fallback: u32,
}

/// A do_view_change the new primary holds (document 02 section 4, step 2).
#[derive(Default)]
struct Dvc {
    present: bool,
    log_view: u32,
    /// The head of the sender's log.
    op: u64,
    commit: u64,
    /// The highest op durable in the sender's WAL.
    durable: u64,
    /// The headers whose slots are faulty, a bit each.
    faulty: u64,
    /// The headers of the last ops of its log, ending at `op`.
    headers: Vec<Header>,
}

impl Dvc {
    fn header(&self, op: u64) -> Option<&Header> {
        let first = self.headers.first()?.op.get();
        self.headers
            .get(usize::try_from(op.checked_sub(first)?).ok()?)
    }

    /// Whether the sender certainly never acknowledged prepare `checksum`
    /// at `op` (document 02 section 2, nack_prepare): its log ends before
    /// it, it holds another prepare there, it holds the header but never
    /// wrote the prepare since its log was last cut, or it holds the
    /// prepare not yet durably. A faulty slot, whose prepare may have been
    /// written and acknowledged, never nacks, nor does an op before the
    /// headers.
    fn nacks(&self, op: u64, checksum: u128) -> bool {
        if op > self.op {
            return true;
        }
        let first = self.headers.first().map_or(op, |h| h.op.get());
        match self.header(op) {
            Some(h) if h.checksum.get() != checksum => true,
            Some(_) => self.faulty & 1 << (op - first) == 0 && self.durable < op,
            None => false,
        }
    }
}

/// A checkpoint the replica takes at an op it executed, whose header is
/// `header` (document 01 section 7).
struct Checkpointing {
    header: Header,
    step: CheckpointStep,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CheckpointStep {
    /// The op's own block is written first, then the state's root block.
    Root { submitted: bool },
    /// The root is written: the superblock update that names it.
    Superblock { root: Reference, submitted: bool },
}

/// A checkpoint a peer names in sync_checkpoint: its op's prepare header
/// and where its state lies in the grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Target {
    header: Header,
    roots: superblock::Checkpoint,
}

/// State sync (document 02 section 5).
#[derive(Clone, Copy)]
enum Sync {
    /// Every peer is asked for its latest checkpoint.
    Asking,
    /// The checkpoint that a replication quorum of peers named, a bit each
    /// in the word, is being made durable in the superblock.
    Adopting(u64),
    /// The checkpoint is durable: the state is loaded from its root block,
    /// then every block the state names is read, and repaired from a peer
    /// where it is missing. A restarted replica loads its checkpoint so too.
    Fetching,
}

pub struct Replica<'a, S> {
    config: Config,
    status: Status,
    view: u32,
    /// The view in which the log was last installed.
    log_view: u32,
    /// Highest op prepared.
    op: u64,
    /// Highest op executed.
    commit_min: u64,
    /// Highest op known committed.
    commit_max: u64,
    /// Highest op handed to the WAL.
    appended: u64,
    /// Highest op the WAL reports durable.
    durable: u64,
    /// Highest op acknowledged with prepare_ok.
    acknowledged: u64,
    /// After a restart with an uncertain head: the highest op it may have
    /// written, and acknowledged, before the crash. An op of its log up to
    /// it whose prepare it has not written again may be one of those, so
    /// it never nacks it; a truncation lowers it.
    written: u64,
    /// After a restart with an uncertain head: the number its
    /// request_start_view carries, new with each restart. A start_view of
    /// its log_view that does not carry it back may be older than ops the
    /// replica acknowledged before the crash.
    nonce: u64,
    /// The header checksum of op `op`: the next prepare's parent.
    parent: u128,
    /// The first timestamp the next prepare may take: op `op`'s timestamp
    /// plus its batch size, or more after a truncation.
    timestamp: u64,
    /// At the primary: the hybrid-clock floor, raised by the timestamps it
    /// assigns (and by other groups' with T5.2.5).
    floor: u64,
    /// The first timestamp the next op executed may take (invariant 5). A
    /// replica that loads a checkpoint starts it past the checkpoint op's
    /// timestamp.
    executed_timestamp: u64,
    /// The peers' wall clocks, sampled by ping and pong.
    clock: Clock,
    ping: Timeout,
    /// The prepares from the oldest not yet both executed and appended to
    /// op `op`, in op order.
    pipeline: VecDeque<Entry>,
    /// Ring replication (document 02 section 3): the primary sends each
    /// prepare to the next replica only, and each backup hands on to the
    /// next one a prepare of its primary that it did not hold; otherwise the
    /// primary sends it to every backup.
    ring: bool,
    /// At the primary: requests waiting for room in the pipeline, each with
    /// the connection it came on.
    requests: VecDeque<(Message, Option<Connection>)>,
    wal: Wal,
    state_machine: S,
    pool: &'a MessagePool,
    /// The primary's commit heartbeat.
    heartbeat: Timeout,
    /// A backup's silence from the primary.
    // shortcut: any prepare or commit of the primary ends the suspicion, so
    // a primary whose heartbeats arrive while its prepares or prepare_oks
    // are lost is never replaced (no abdication, open point O1 of document
    // 02a); revisit if the liveness checker (T2.3.3) finds a group stuck so.
    suspicion: Timeout,
    /// To each replica, by index; this replica's own entry stays unused.
    links: Vec<Link>,
    inbound: Vec<Inbound>,
    accepting: bool,
    received: [u64; COMMANDS],
    dropped: [u64; Dropped::ALL.len()],
    busy: u64,
    gaps: u64,
    refused: u64,
    replies: u64,
    /// The checksum of op 0, the root of the hash chain.
    root: u128,
    /// Where view and log_view are made durable before the replica acts on
    /// them.
    superblock: Superblock,
    /// A superblock update is in flight.
    persisting: bool,
    /// The headers of the last ops of the log installed with `log_view`,
    /// oldest first; past `op`, the ones whose prepares are still to come.
    log_headers: VecDeque<Header>,
    /// At the primary: commit_max when its view started. Ops up to it were
    /// committed in earlier views.
    view_commit: u64,
    /// start_view_change votes for `vote_view`, a bit per replica.
    votes: u64,
    vote_view: u32,
    /// The replica votes: it suspects the primary, or its view change
    /// stalled.
    voting: bool,
    /// do_view_change was sent, or recorded at the new primary, in this view.
    dvc_sent: bool,
    /// At the new primary: the do_view_change of each replica in its view.
    dvcs: Vec<Dvc>,
    /// A start_view to adopt: its view and commit.
    start_view: Option<(u32, u64)>,
    /// The headers of the log being installed (at a new primary, those of
    /// the do_view_change selected, whose (log_view, op) is `target_key`)
    /// or adopted (those of the start_view), extended backward by repair
    /// until this replica's log can be checked against them; `target_from`
    /// sent them.
    target: Vec<Header>,
    target_key: Option<(u32, u64)>,
    target_from: u8,
    /// Headers parsed from a received message.
    scratch: Vec<Header>,
    /// A backup in status normal heard that its primary's log goes past its
    /// own headers: repair asks for the start_view.
    stale: bool,
    /// A repair request is in flight; `repair` resends it, to the next peer
    /// (`repair_attempt` picks it), if no answer comes.
    repair_sent: bool,
    repair: Timeout,
    repair_attempt: u32,
    /// The slots, by op modulo the slot count, whose prepare a read found
    /// damaged, and how many there are. Such a slot never nacks.
    faulty: Vec<bool>,
    faulty_count: u32,
    /// Per peer: the ops it asked for that are read from the WAL, up to
    /// [`PIPELINE`] for a backup catching up, in the order asked, each
    /// with its prepare once read: a backup takes only the op after its
    /// log's end, so the answers go out in that order. In this replica's
    /// own entry, at most one, a faulty slot read again, which a transient
    /// read fault may have marked.
    serving: Vec<VecDeque<(u64, Option<Message>)>>,
    /// At a new primary: the replicas that sent nack_prepare for op
    /// `nack.0` with checksum `nack.1`, a bit each.
    nack: (u64, u128, u64),
    /// The op of the request_prepare repair sent last.
    asked: u64,
    /// Prepares taken from repair, appended or rewritten.
    repaired: u64,
    nacks_sent: u64,
    /// Answers that an op is outside a peer's WAL.
    unavailable: u64,
    /// The last ops dropped from the log, or from the log being installed,
    /// as (op, checksum), and how many were dropped in all.
    truncated: VecDeque<(u64, u128, u32)>,
    truncations: u64,
    /// Views whose change waits for a prepare only repair can bring.
    repairs: u64,
    /// The view in which `repairs` last counted.
    blocked_view: Option<u32>,
    /// The highest view, and log_view, a sent message stands on.
    sent_view: u32,
    sent_log_view: u32,
    /// The grid, its repair from peers and its scrubber.
    grid: GridRepair,
    /// While a restarted replica loads its state; it then takes the status
    /// recovery leads to.
    opening: Option<Opening>,
    /// A prepare read from the WAL for this replica itself: to execute it
    /// (replay), or to hold it again for a primary's pipeline.
    loaded: Option<(u64, Message)>,
    /// Messages sent, by command.
    sent: [u64; COMMANDS],
    /// The op of the durable checkpoint, the one the superblock names, or
    /// zero.
    checkpoint_op: u64,
    /// The checkpoint being taken at the op executed last.
    checkpointing: Option<Checkpointing>,
    /// The first op of the log whose header the replica holds: the
    /// checkpoint it restarted from or adopted by state sync, whose header
    /// is `start_header`, or zero. The ops before it are covered by that
    /// checkpoint.
    log_start: u64,
    start_header: Option<Header>,
    sync: Option<Sync>,
    /// While syncing: the checkpoint each peer named last, by replica.
    answers: Vec<Option<Target>>,
    /// The peers that answered that what repair asked for is outside their
    /// WAL, a bit each: when every other replica has, the replica syncs.
    unavailable_peers: u64,
    /// State syncs finished, and checkpoints adopted by them.
    syncs: u64,
    adopted: u64,
}

impl<'a, S: StateMachine> Replica<'a, S> {
    /// A replica of a new group, on a data file just formatted, in status
    /// normal at view zero with an empty log, with buffers from `pool`. It
    /// starts connecting to its peers at once.
    pub fn new<I: Io>(io: &mut I, config: Config, state_machine: S, pool: &'a MessagePool) -> Self {
        let mut this = Self::build(io, config, state_machine, pool, true);
        this.begin(io);
        this
    }

    /// A replica restarted on the data file of a replica that ran before
    /// (document 02 section 5, "Recovery after crash"): in status
    /// recovering, it opens the superblock and recovers the WAL, then takes
    /// the status they lead to and connects to its peers. Its state machine
    /// is empty: it executes the committed ops again from op 1.
    pub fn open<I: Io>(
        io: &mut I,
        config: Config,
        state_machine: S,
        pool: &'a MessagePool,
    ) -> Self {
        let mut this = Self::build(io, config, state_machine, pool, false);
        this.status = Status::Recovering;
        this.opening = Some(Opening::Superblock);
        this.superblock.open(io);
        this
    }

    /// Whether the replica is still loading its state after a restart.
    pub fn opening(&self) -> bool {
        self.opening.is_some()
    }

    /// The replica, before it connects; `formatted` if its data file was
    /// just formatted, else its superblock is still to be opened.
    fn build<I: Io>(
        io: &mut I,
        config: Config,
        state_machine: S,
        pool: &'a MessagePool,
        formatted: bool,
    ) -> Self {
        let count = config.peers.len();
        // The primary keeps acknowledgements as a bit per replica.
        assert!(0 < count && count <= 64);
        assert!(usize::from(config.replica) < count);
        // shortcut: the process configuration is the default one; take it as
        // a parameter once `granite start` reads it.
        let c = PROCESS_CONFIG_DEFAULT;
        let (group, replica) = (config.group, config.replica);
        // Op 0 is the root of every replica's hash chain.
        let root = checksum(&config.cluster.to_le_bytes());
        let buffer = pool
            .acquire()
            .expect("a buffer for the WAL's header writes");
        let identity = Identity {
            cluster: config.cluster,
            group,
            replica,
        };
        let staging = pool.acquire().expect("a buffer for the superblock");
        let superblock = match formatted {
            true => Superblock::formatted(identity, tag(T_SUPERBLOCK, 0), staging),
            false => Superblock::new(identity, tag(T_SUPERBLOCK, 0), staging),
        };
        Replica {
            status: Status::Normal,
            view: 0,
            log_view: 0,
            op: 0,
            commit_min: 0,
            commit_max: 0,
            appended: 0,
            durable: 0,
            acknowledged: 0,
            written: 0,
            nonce: 0,
            parent: root,
            timestamp: 0,
            floor: 0,
            executed_timestamp: 0,
            clock: Clock::new(replica, u8::try_from(count).expect("at most 64")),
            ping: Timeout::new(PING_INTERVAL, 0, group, replica, 3),
            pipeline: VecDeque::with_capacity(PIPELINE),
            ring: RING,
            requests: VecDeque::with_capacity(REQUESTS_MAX),
            wal: Wal::new(tag(T_WAL, 0), buffer, 0, root),
            state_machine,
            pool,
            heartbeat: Timeout::new(c.heartbeat_interval_ms * MILLISECOND, 0, group, replica, 0),
            suspicion: Timeout::new(
                c.suspicion_timeout_ms * MILLISECOND,
                c.suspicion_jitter_max_ms * MILLISECOND,
                group,
                replica,
                1,
            ),
            links: (0..count)
                .map(|_| Link {
                    queue: VecDeque::with_capacity(OUTBOX),
                    ..Link::default()
                })
                .collect(),
            inbound: Vec::with_capacity(INBOUND_PER_REPLICA * count),
            accepting: false,
            received: [0; COMMANDS],
            dropped: [0; Dropped::ALL.len()],
            busy: 0,
            gaps: 0,
            refused: 0,
            replies: 0,
            root,
            superblock,
            persisting: false,
            log_headers: VecDeque::with_capacity(LOG_HEADERS_MAX),
            view_commit: 0,
            votes: 0,
            vote_view: 0,
            voting: false,
            dvc_sent: false,
            dvcs: (0..count)
                .map(|_| Dvc {
                    headers: Vec::with_capacity(VIEW_HEADERS),
                    ..Dvc::default()
                })
                .collect(),
            start_view: None,
            target: Vec::with_capacity(LOG_HEADERS_MAX),
            target_key: None,
            target_from: 0,
            scratch: Vec::with_capacity(VIEW_HEADERS),
            stale: false,
            repair_sent: false,
            repair: Timeout::new(c.heartbeat_interval_ms * MILLISECOND, 0, group, replica, 2),
            repair_attempt: 0,
            faulty: vec![false; SLOTS as usize],
            faulty_count: 0,
            serving: (0..count)
                .map(|_| VecDeque::with_capacity(PIPELINE))
                .collect(),
            nack: (0, 0, 0),
            asked: 0,
            repaired: 0,
            nacks_sent: 0,
            unavailable: 0,
            truncated: VecDeque::with_capacity(TRUNCATED_KEPT),
            truncations: 0,
            repairs: 0,
            blocked_view: None,
            sent_view: 0,
            sent_log_view: 0,
            grid: GridRepair::new(
                tag(T_GRID, 0),
                group,
                replica,
                count,
                c.heartbeat_interval_ms * MILLISECOND,
                io.monotonic(),
            ),
            opening: None,
            loaded: None,
            sent: [0; COMMANDS],
            checkpoint_op: 0,
            checkpointing: None,
            log_start: 0,
            start_header: None,
            sync: None,
            answers: vec![None; config.peers.len()],
            unavailable_peers: 0,
            syncs: 0,
            adopted: 0,
            config,
        }
    }

    /// Starts the replica's timeouts, connections and pings.
    fn begin<I: Io>(&mut self, io: &mut I) {
        self.arm(io.monotonic());
        self.connect(io);
        self.send_ping(io);
    }

    /// A step of loading a restarted replica's state: `completion`, or a
    /// tick that resubmits what the storage refused.
    fn open_step<I: Io>(&mut self, io: &mut I, completion: Option<Completion>) {
        match (&mut self.opening, completion) {
            (Some(Opening::Superblock), Some(completion)) => {
                if let Some(result) = self.superblock.complete(io, completion) {
                    // A replica that cannot read its superblock stops, as one
                    // that cannot write it does.
                    result.expect("the superblock opens, or the replica stops");
                    let mut recovery = Recovery::new(tag(T_WAL, 0));
                    recovery.pump(io, self.pool);
                    self.opening = Some(Opening::Wal(recovery));
                }
            }
            (Some(Opening::Superblock), None) => self.superblock.resume(io),
            (Some(Opening::Wal(recovery)), completion) => {
                match completion {
                    Some(completion) => recovery.complete(io, self.pool, completion),
                    None => recovery.pump(io, self.pool),
                }
                if recovery.done() {
                    let Some(Opening::Wal(recovery)) = self.opening.take() else {
                        unreachable!("matched")
                    };
                    self.recover(io, &recovery);
                }
            }
            (None, _) => unreachable!("only while opening"),
        }
    }

    /// The superblock is open and the WAL recovered (document 02 section 5,
    /// "Recovery after crash"): rebuilds the log from the WAL, checked
    /// against the headers of the log installed with log_view, and takes
    /// status:
    /// - `recovering_head` if the head is uncertain: the log cannot be
    ///   checked as far as the replica may have acknowledged. It neither
    ///   votes nor acknowledges until a start_view fixes the head.
    /// - Else `view_change` if it had joined a view it has not installed;
    ///   `recovering`, voting for the next view, if it was the primary of
    ///   its view; and `normal` as a backup otherwise.
    ///
    /// The log is its ops from the checkpoint op, or op 1, that chain to one
    /// another and to the installed headers, then those headers still to
    /// come. The state is the checkpoint's, loaded from its root block, and
    /// the replica executes again the ops after it. The head is
    /// uncertain when, after them, an op of log_view may still follow:
    /// - an entry of the header ring up to its head is damaged and the
    ///   slot's prepare does not name the op (a hole);
    /// - the WAL ends, or leaves the installed log, before the installed
    ///   headers start, so that what it holds cannot be checked;
    /// - the entry after the WAL's head is damaged, or one after the log
    ///   names an op of log_view.
    ///
    /// Ops of the WAL past the log, a truncation's leftovers on disk, are
    /// dropped, unless the head is uncertain: then they stay, as copies
    /// named by their checksums, until appends overwrite them. Ops it holds
    /// whose slot is corrupt are faulty, repaired from peers and never
    /// nacked.
    fn recover<I: Io>(&mut self, io: &mut I, recovery: &Recovery) {
        let record = self.superblock.record().expect("opened");
        let (vsr, roots) = (record.vsr.clone(), record.checkpoint);
        (self.view, self.log_view, self.vote_view) = (vsr.view, vsr.log_view, vsr.view);
        self.sent_view = vsr.view;
        let installed: Vec<Header> = vsr
            .headers
            .iter()
            .map(|bytes| *Header::decode(bytes).expect("a header the replica wrote"))
            .collect();
        let first = installed.first().map_or(1, |h| h.op.get());
        let last = installed.last().map_or(0, |h| h.op.get());
        let named = |op: u64| {
            (first..=last)
                .contains(&op)
                .then(|| installed[(op - first) as usize])
        };
        let buffer = self
            .pool
            .acquire()
            .expect("a buffer for the WAL's header writes");
        self.wal = recovery.wal(tag(T_WAL, 0), buffer, self.root);
        let head = recovery.head();
        let wal = &self.wal;
        let held = |op: u64| (op <= head).then(|| wal.header_of(op).copied()).flatten();
        let log_view = self.log_view;
        // The log goes on from the checkpoint: the WAL may have overwritten
        // every op before it.
        let start = (vsr.checkpoint_header.as_ref())
            .map(|bytes| *Header::decode(bytes).expect("a header the replica wrote"));
        let checkpoint = vsr.checkpoint_op;
        assert_eq!(start.map_or(0, |h| h.op.get()), checkpoint);
        let (mut op, mut parent) = (checkpoint, start.map_or(self.root, |h| h.checksum.get()));
        let uncertain = loop {
            let k = op + 1;
            let at = held(k);
            let on_log = match (at, named(k)) {
                (Some(w), Some(n)) => w.checksum == n.checksum,
                // Past the installed headers, only ops of log_view follow.
                (Some(w), None) => k < first || w.view.get() == log_view,
                (None, _) => false,
            };
            if let Some(w) = at.filter(|w| on_log && w.parent.get() == parent) {
                op = k;
                parent = w.checksum.get();
                continue;
            }
            // A hole: no entry, or a corrupt slot, whose entry may be older
            // than its last prepare, as a lost header write keeps the one
            // before.
            let hole = at.is_none() || recovery.slot(k % SLOTS) == Slot::Corrupt;
            // An op after the head may have been appended (document 01).
            break recovery.uncertain()
                || if k <= last {
                    // Its ops must lead into the installed headers.
                    k < first
                        || named(k).expect("named").parent.get() != parent
                        || k <= head && hole
                } else if k > head {
                    false
                } else {
                    // A hole, an op of log_view that does not chain, or a later
                    // op of log_view.
                    hole || at.is_some_and(|w| w.view.get() == log_view)
                        || (k + 1..=head).any(|q| held(q).is_some_and(|w| w.view.get() == log_view))
                };
        };
        // With its head uncertain, the WAL keeps its ops past the log until
        // a start_view fixes the head: one may be the only intact copy of a
        // committed op, which it serves to its peers.
        if op < head && !uncertain {
            self.wal.truncate(op, parent);
        }
        if op > head {
            // Its WAL holds nothing past the checkpoint.
            self.wal.reset(op, parent);
        }
        if checkpoint > 0 {
            self.wal.checkpointed(checkpoint);
        }
        (self.checkpoint_op, self.log_start, self.start_header) = (checkpoint, checkpoint, start);
        self.commit_min = checkpoint;
        if let Some(h) = start {
            // Every event of the checkpoint op comes before the next op's.
            self.executed_timestamp = h.timestamp.get() + 1;
        }
        for k in checkpoint + 1..=op {
            if recovery.slot(k % SLOTS) == Slot::Corrupt {
                self.set_faulty(k, true);
            }
        }
        (self.op, self.parent, self.appended, self.durable) = (op, parent, op, op);
        if uncertain {
            // The op after the WAL's head may be the one whose entry is
            // damaged.
            self.written = head + 1;
            self.nonce = io.realtime().cast_unsigned().max(1);
        }
        if let Some(h) = self.prepare_header(op) {
            // Its events are not known without the body: no more than its
            // size (`Replica::events`).
            self.timestamp = h.timestamp.get() + u64::from(h.size.get());
        }
        if uncertain {
            self.status = Status::RecoveringHead;
        } else {
            let to_come = installed.iter().filter(|h| h.op.get() > op);
            self.log_headers.extend(to_come);
            self.status = if self.log_view < self.view {
                Status::ViewChange
            } else if self.primary() == self.config.replica {
                Status::Recovering
            } else {
                Status::Normal
            };
        }
        // The primary that prepared the log's last op had committed every op
        // `PIPELINE` before it.
        self.commit_max = (self.log_op().saturating_sub(PIPELINE as u64)).max(checkpoint);
        self.begin(io);
        if checkpoint > 0 {
            // It cannot tell a checkpoint it took from one it adopted and had
            // not finished fetching: either way it loads it as a sync does.
            // shortcut: every restart reads every block of the state before
            // it executes again; once the forest makes the state large
            // (T2.3.1), record in the superblock that the blocks are held.
            self.sync = Some(Sync::Fetching);
            self.fetch(io, roots.manifest);
        }
        match self.status {
            Status::Recovering => self.on_suspicion(io),
            Status::ViewChange => self.advance(io),
            Status::Normal | Status::RecoveringHead => self.execute(io),
        }
    }

    pub fn status(&self) -> Status {
        self.status
    }

    pub fn view(&self) -> u32 {
        self.view
    }

    pub fn log_view(&self) -> u32 {
        self.log_view
    }

    pub fn op(&self) -> u64 {
        self.op
    }

    pub fn commit_min(&self) -> u64 {
        self.commit_min
    }

    pub fn commit_max(&self) -> u64 {
        self.commit_max
    }

    /// Highest op the WAL reports durable.
    pub fn durable(&self) -> u64 {
        self.durable
    }

    /// Highest op this replica sent prepare_ok for.
    pub fn acknowledged(&self) -> u64 {
        self.acknowledged
    }

    /// Prepares held: at the primary, those not yet committed.
    pub fn pipeline(&self) -> usize {
        self.pipeline.len()
    }

    /// Replicates by the ring, the default, or with `false` directly from
    /// the primary to every backup. Every replica of a group replicates the
    /// same way.
    pub fn set_ring(&mut self, ring: bool) {
        self.ring = ring;
    }

    /// Requests waiting at the primary for room in the pipeline.
    pub fn queued(&self) -> usize {
        self.requests.len()
    }

    /// Requests refused with [`Busy`].
    pub fn busy(&self) -> u64 {
        self.busy
    }

    /// Prepares not written because they do not extend the chain: a gap
    /// before them, or another parent. Repair (T2.2.4) starts from them.
    pub fn gaps(&self) -> u64 {
        self.gaps
    }

    /// Prepares a backup in status normal did not take for lack of room:
    /// its pipeline full, or its WAL holding ops its checkpoint still
    /// needs. The primary sends them again, or repair brings them.
    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// Replies made by the primary, sent or not.
    pub fn replies(&self) -> u64 {
        self.replies
    }

    /// The header of op `op` of the log, if this replica holds its prepare
    /// and the header is still in memory or in the WAL.
    pub fn prepare_header(&self, op: u64) -> Option<Header> {
        if op == 0 || op > self.op || op < self.log_start {
            return None;
        }
        if op == self.log_start {
            return self.start_header;
        }
        if let Some(i) = self.index(op) {
            return Some(*Header::decode(self.pipeline[i].message.bytes()).expect("sealed"));
        }
        self.wal.header_of(op).copied()
    }

    /// The op of the durable checkpoint, or zero.
    pub fn checkpoint_op(&self) -> u64 {
        self.checkpoint_op
    }

    /// The durable checkpoint as the superblock names it: its op's prepare
    /// header and where its state lies in the grid. None before the first,
    /// or while the superblock is being opened.
    pub fn checkpoint(&self) -> Option<(Header, superblock::Checkpoint)> {
        let record = self.superblock.record()?;
        let header = record.vsr.checkpoint_header.as_ref()?;
        Some((*Header::decode(header).expect("written"), record.checkpoint))
    }

    /// Whether the replica is syncing: from the moment it finds it lags
    /// further than its peers' WALs reach, or restarts from a checkpoint,
    /// until it holds every block of the checkpoint it adopted. It serves no
    /// reads and executes nothing meanwhile.
    pub fn syncing(&self) -> bool {
        self.sync.is_some()
    }

    /// Whether the replica has adopted a checkpoint by sync, or restarted
    /// from one, and is fetching its blocks.
    pub fn fetching(&self) -> bool {
        matches!(self.sync, Some(Sync::Fetching))
    }

    /// The op of the checkpoint a quorum named that the replica makes
    /// durable, while it does: the superblock update that is the sync's
    /// commit point, or the wait for the old state to settle before it.
    pub fn adopting(&self) -> Option<u64> {
        let Some(Sync::Adopting(named)) = self.sync else {
            return None;
        };
        let target = self.answers[named.trailing_zeros() as usize].expect("named");
        Some(target.header.op.get())
    }

    /// State syncs finished, and checkpoints adopted from peers.
    pub fn syncs(&self) -> (u64, u64) {
        (self.syncs, self.adopted)
    }

    /// The last ops this replica dropped from its log, or from the log it
    /// installed as a new primary, as (op, checksum, the view it was in),
    /// oldest first: the last `TRUNCATED_KEPT` of [`Replica::truncations`].
    pub fn truncated(&self) -> &VecDeque<(u64, u128, u32)> {
        &self.truncated
    }

    /// Ops dropped in all.
    pub fn truncations(&self) -> u64 {
        self.truncations
    }

    /// Views whose change waited for repair: for a prepare the new primary
    /// lacks, or for headers to check a log against.
    pub fn repairs(&self) -> u64 {
        self.repairs
    }

    /// Prepares taken from repair, appended or rewritten.
    pub fn repaired(&self) -> u64 {
        self.repaired
    }

    /// nack_prepare messages sent.
    pub fn nacks_sent(&self) -> u64 {
        self.nacks_sent
    }

    /// Answers from peers that an op is outside their WAL.
    pub fn unavailable(&self) -> u64 {
        self.unavailable
    }

    /// Slots of the log whose prepare a read found damaged, not yet
    /// rewritten.
    pub fn faulty(&self) -> u32 {
        self.faulty_count
    }

    /// Whether a read found the slot of op `op`, which this replica holds,
    /// damaged.
    pub fn damaged(&self, op: u64) -> bool {
        self.is_faulty(op)
    }

    /// Whether this replica's do_view_change, sent now, would nack prepare
    /// `checksum` at op `op` ([`Dvc::nacks`]): a checker counts the
    /// replicas that would towards a nack quorum.
    pub fn nacks(&self, op: u64, checksum: u128) -> bool {
        let dvc = Dvc {
            present: true,
            log_view: self.log_view,
            op: self.log_op(),
            commit: self.commit_max,
            durable: self.durable,
            faulty: self.faulty_bits(),
            headers: (self.window(self.log_op()))
                .map_while(|k| self.log_header(k))
                .collect(),
        };
        dvc.nacks(op, checksum)
    }

    /// The do_view_change's bits of the ops of its headers that it never
    /// nacks: the slots a read or recovery found damaged, and the ops it
    /// may have written before a restart and not durably since, so may
    /// have acknowledged.
    fn faulty_bits(&self) -> u64 {
        let first = *self.window(self.log_op()).start();
        self.window(self.log_op())
            .filter(|&op| self.is_faulty(op) || self.durable < op && op <= self.written)
            .fold(0, |bits, op| bits | 1 << (op - first))
    }

    /// Whether the WAL keeps op `op`, past the log, with checksum
    /// `checksum`: a copy from before a restart with an uncertain head,
    /// which the replica serves to its peers.
    pub fn keeps(&self, op: u64, checksum: u128) -> bool {
        self.kept(op, checksum)
    }

    /// The header the WAL's header ring holds for op `op`, in the log or
    /// not: for a checker, of the prepares before the checkpoint a log
    /// starts from, which the replica serves by checksum.
    pub fn wal_header(&self, op: u64) -> Option<Header> {
        self.wal.header_of(op).copied()
    }

    /// The head of the log: its last op, prepare held or not.
    pub fn log_head(&self) -> u64 {
        self.log_op()
    }

    /// The highest view, and log_view, that a message this replica sent
    /// stands on, start_view_change votes aside. Both must be durable.
    pub fn sent_views(&self) -> (u32, u32) {
        (self.sent_view, self.sent_log_view)
    }

    pub fn state_machine(&self) -> &S {
        &self.state_machine
    }

    /// The heartbeat and suspicion timeouts.
    pub fn timeouts(&self) -> [&Timeout; 2] {
        [&self.heartbeat, &self.suspicion]
    }

    /// Messages of `command` sent, queued or not.
    pub fn sent(&self, command: Command) -> u64 {
        self.sent[command as usize]
    }

    /// Messages of `command` dispatched.
    pub fn received(&self, command: Command) -> u64 {
        self.received[command as usize]
    }

    /// Messages dropped for `reason`.
    pub fn dropped(&self, reason: Dropped) -> u64 {
        self.dropped[reason as usize]
    }

    fn replica_count(&self) -> u8 {
        u8::try_from(self.config.peers.len()).expect("checked in new")
    }

    fn primary(&self) -> u8 {
        self.primary_of(self.view)
    }

    fn primary_of(&self, view: u32) -> u8 {
        u8::try_from(view % u32::from(self.replica_count())).expect("below the replica count")
    }

    /// Whether this replica is the primary of a normal view.
    fn is_primary(&self) -> bool {
        self.status == Status::Normal && self.primary() == self.config.replica
    }

    /// The replication quorum (document 02 section 1).
    fn quorum(&self) -> u32 {
        u32::from(self.replica_count()).div_ceil(2)
    }

    /// The view-change quorum: a majority (document 02 section 1).
    fn view_quorum(&self) -> u32 {
        u32::from(self.replica_count()) / 2 + 1
    }

    /// The nack quorum: so many replicas that never acknowledged a prepare
    /// leave too few others to have committed it (document 02 section 1).
    fn nack_quorum(&self) -> u32 {
        u32::from(self.replica_count()) - self.quorum() + 1
    }

    /// The checksum of op `op` of this replica's log, while it holds it.
    fn checksum_at(&self, op: u64) -> Option<u128> {
        if op == 0 {
            return Some(self.root);
        }
        self.prepare_header(op).map(|h| h.checksum.get())
    }

    /// The head of the log: its last prepare held, or the last header of
    /// the log installed with log_view whose prepare is still to come.
    fn log_op(&self) -> u64 {
        self.log_headers
            .back()
            .map_or(self.op, |h| h.op.get().max(self.op))
    }

    /// The header of op `op` of the log, prepare held or not.
    pub fn log_header(&self, op: u64) -> Option<Header> {
        if op <= self.op {
            return self.prepare_header(op);
        }
        let first = self.log_headers.front()?.op.get();
        self.log_headers
            .get(usize::try_from(op.checked_sub(first)?).ok()?)
            .copied()
    }

    /// The checksum of op `op` of the log, op 0 being the root.
    fn log_checksum(&self, op: u64) -> Option<u128> {
        if op == 0 {
            return Some(self.root);
        }
        self.log_header(op).map(|h| h.checksum.get())
    }

    /// The header of op `op` of the log being installed or adopted.
    fn target_header(&self, op: u64) -> Option<&Header> {
        let first = self.target.first()?.op.get();
        self.target
            .get(usize::try_from(op.checked_sub(first)?).ok()?)
    }

    /// The oldest op the WAL still holds: ops before it are outside the WAL
    /// window, and a request for one is answered "not available".
    fn wal_first(&self) -> u64 {
        self.op.saturating_sub(SLOTS - 1).max(1).max(self.log_start)
    }

    /// The ops of the last [`VIEW_HEADERS`] headers of a log whose head is
    /// `op`, from the start of the log at most, or from a checkpoint op
    /// after that whose header starts those held: a peer whose log starts
    /// at that checkpoint sent them, and holds none before it.
    fn window(&self, op: u64) -> RangeInclusive<u64> {
        let first = (*window(op).start()).max(self.log_start);
        let held = (first..=op)
            .rev()
            .take_while(|&k| self.log_header(k).is_some())
            .last();
        match held {
            Some(start) if start > first && start.is_multiple_of(CHECKPOINT_INTERVAL) => start..=op,
            _ => first..=op,
        }
    }

    /// Whether a read found the slot of op `op`, which this replica holds,
    /// damaged.
    fn is_faulty(&self, op: u64) -> bool {
        (self.wal_first()..=self.op).contains(&op) && self.faulty[(op % SLOTS) as usize]
    }

    fn set_faulty(&mut self, op: u64, faulty: bool) {
        let slot = &mut self.faulty[(op % SLOTS) as usize];
        if *slot != faulty {
            *slot = faulty;
            if faulty {
                self.faulty_count += 1;
            } else {
                self.faulty_count -= 1;
            }
        }
    }

    /// Whether the primary may commit `entry`: a replication quorum holds
    /// it durably, the primary included.
    fn replicated(&self, entry: &Entry) -> bool {
        entry.acks & 1 << self.config.replica != 0 && entry.acks.count_ones() >= self.quorum()
    }

    fn index(&self, op: u64) -> Option<usize> {
        let first = self.pipeline.front()?.op;
        let index = usize::try_from(op.checked_sub(first)?).ok()?;
        (index < self.pipeline.len()).then_some(index)
    }

    /// Arms the timeouts of the replica's role in its view. In a view change
    /// the heartbeat resends do_view_change and the suspicion timeout ends
    /// the attempt with a vote for the next view.
    fn arm(&mut self, now: u64) {
        if self.is_primary() {
            self.heartbeat.start(now);
            self.suspicion.stop();
        } else if self.status == Status::ViewChange {
            self.heartbeat.start(now);
            self.suspicion.start(now);
        } else if self.status == Status::RecoveringHead {
            // It never votes; repair asks for the start_view.
            self.heartbeat.stop();
            self.suspicion.stop();
        } else {
            self.heartbeat.stop();
            self.suspicion.start(now);
        }
    }

    /// Checks a received message and hands it to its command's handler, or
    /// drops and counts it. A request taken this way has no connection to
    /// reply on.
    pub fn receive<I: Io>(&mut self, io: &mut I, bytes: &[u8]) {
        self.receive_on(io, bytes, None);
    }

    fn receive_on<I: Io>(&mut self, io: &mut I, bytes: &[u8], from: Option<Connection>) {
        match self.check(bytes, from) {
            Ok(header) => self.dispatch(io, &header, &bytes[HEADER..], from),
            Err(reason) => self.dropped[reason as usize] += 1,
        }
    }

    /// Checks a message received on `from`, an accepted connection, if
    /// any.
    fn check(&mut self, bytes: &[u8], from: Option<Connection>) -> Result<Header, Dropped> {
        if self.opening.is_some() {
            return Err(Dropped::WrongStatus); // Its state is not loaded yet.
        }
        let header = match Header::decode(bytes) {
            Ok(header) => *header,
            Err(Error::Command) => return Err(Dropped::UnknownCommand),
            Err(_) => return Err(Dropped::Invalid),
        };
        if header.check_body(&bytes[HEADER..]).is_err() {
            return Err(Dropped::Invalid);
        }
        if header.cluster.get() != self.config.cluster {
            return Err(Dropped::WrongCluster);
        }
        if header.group.get() != self.config.group {
            return Err(Dropped::WrongGroup);
        }
        let command = header.command().expect("decode checked the command");
        // A client's request names no replica.
        if command != Command::Request && header.replica >= self.replica_count() {
            return Err(Dropped::Invalid);
        }
        // A connection that carried a request, in any status, is a
        // client's, and a client sends nothing else: a pong on it is the
        // view hint, which only clients receive.
        if let Some(inbound) = (self.inbound.iter_mut()).find(|c| Some(c.connection) == from) {
            let request = command == Command::Request;
            inbound.client |= request;
            if inbound.client && !request {
                return Err(Dropped::NotForReplica);
            }
        }
        if !accepted(command)?.contains(&self.status) {
            return Err(Dropped::WrongStatus);
        }
        Ok(header)
    }

    /// One entry per command; the handlers of the protocol fill them in.
    fn dispatch<I: Io>(
        &mut self,
        io: &mut I,
        header: &Header,
        body: &[u8],
        from: Option<Connection>,
    ) {
        let command = header.command().expect("checked");
        self.received[command as usize] += 1;
        use Command as C;
        match command {
            // A backup answers with the view hint, from which the client
            // finds the primary. A busy primary's refusal is counted.
            C::Request => {
                if self.is_primary() {
                    let _ = self.queue(io, header, body, from);
                } else if let Some(connection) = from {
                    self.hint(io, connection);
                }
            }
            C::Prepare => {
                // An answer to this replica's repair is the primary's
                // prepare from whichever replica held it, and so may be a
                // copy of an op it holds: no sign that the primary lives,
                // so it ends no suspicion. `asked` is the latest op asked
                // for, which a damaged slot's repair may set below the log.
                if header.op.get() > self.asked.max(self.op) {
                    self.heard(io, header);
                }
                self.on_prepare(io, header, body);
            }
            C::Commit => {
                self.heard(io, header);
                if self.is_from_primary(header) {
                    // In ring replication the heartbeat outruns the ring:
                    // the commit known since the last one must lag too.
                    let known = self.commit_max;
                    self.commit_max = self.commit_max.max(header.commit.get());
                    // Committed ops past the log's headers: ask for them.
                    let seen = if self.ring { known } else { self.commit_max };
                    self.stale |= seen > self.log_op();
                    self.lags(self.commit_max);
                    self.execute(io);
                } else {
                    self.behind(io, header);
                }
            }
            C::PrepareOk => self.on_prepare_ok(io, header),
            C::StartViewChange => self.on_start_view_change(io, header),
            C::DoViewChange => self.on_do_view_change(io, header, body),
            C::StartView => self.on_start_view(io, header, body),
            C::RequestStartView => {
                if self.is_primary() && header.replica != self.config.replica {
                    self.send_start_view(io, Some(header));
                }
            }
            // Repair (section 5). A view change carries its nacks in
            // do_view_change (open point O4 of document 02a); nack_prepare
            // answers a new primary's request_prepare.
            C::RequestHeaders => self.on_request_headers(io, header, body),
            C::Headers => self.on_headers(header, body),
            C::RequestPrepare => self.on_request_prepare(io, header, body),
            C::NackPrepare => self.on_nack_prepare(io, header, body),
            // Grid repair (section 5) and state sync.
            C::RequestBlock => self.on_request_block(io, header, body),
            C::Block => self.on_block(io, header, body),
            C::RequestSyncCheckpoint => self.on_request_sync_checkpoint(io, header),
            C::SyncCheckpoint => self.on_sync_checkpoint(io, header, body),
            // Clock samples (section 6).
            C::Ping => self.on_ping(io, header),
            C::Pong => {
                let (sent, wall) = (header.op.get(), header.timestamp.get());
                self.clock.learn(&*io, header.replica, sent, wall);
                // The clock may now be synchronised.
                self.prepare(io);
            }
            // Cross-shard transactions (document 04 section 4).
            C::Propose | C::Vote => {}
            C::Reply | C::Eviction => unreachable!("check drops what only clients receive"),
        }
    }

    /// A prepare or commit: from the primary of this view, it ends the
    /// backup's suspicion and its vote, and the votes it heard are dropped.
    fn heard<I: Io>(&mut self, io: &mut I, header: &Header) {
        if self.is_from_primary(header) {
            self.suspicion.start(io.monotonic());
            self.voting = false;
            self.votes = 0;
        }
    }

    /// A prepare or commit of a later view, or of this view while this
    /// replica is still in its view change: asks that view's primary for
    /// the start_view (document 02 section 4).
    fn behind<I: Io>(&mut self, io: &mut I, header: &Header) {
        let view = header.view.get();
        let later = view > self.view || view == self.view && self.status == Status::ViewChange;
        // The request stands on this replica's view: once it is durable;
        // the next commit asks again.
        let durable = self.superblock.record().expect("formatted").vsr.view == self.view;
        if later
            && durable
            && header.replica == self.primary_of(view)
            && header.replica != self.config.replica
            && self.log_view < view
        {
            let mut request = self.header(Command::RequestStartView);
            if let Some(message) = self.message(&mut request) {
                self.send(io, header.replica, &message);
            }
        }
    }

    /// Whether this replica is a backup in status normal and `header` comes
    /// from the primary of its view.
    fn is_from_primary(&self, header: &Header) -> bool {
        self.status == Status::Normal
            && header.view.get() == self.view
            && header.replica == self.primary()
            && header.replica != self.config.replica
    }

    /// A client request, taken at the primary as one received with no
    /// connection to reply on: it is prepared once the pipeline has room.
    /// Refused with [`Busy`] when the queue is full.
    pub fn request<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) -> Result<(), Busy> {
        assert!(self.is_primary(), "requests go to the primary");
        assert_eq!(header.command(), Some(Command::Request));
        assert_eq!(header.check_body(body), Ok(()));
        self.queue(io, header, body, None)
    }

    fn queue<I: Io>(
        &mut self,
        io: &mut I,
        header: &Header,
        body: &[u8],
        client: Option<Connection>,
    ) -> Result<(), Busy> {
        assert!(self.is_primary());
        let message = (self.requests.len() < REQUESTS_MAX)
            .then(|| self.pool.acquire())
            .flatten();
        let Some(mut message) = message else {
            self.busy += 1;
            return Err(Busy);
        };
        let bytes = message.bytes_mut().expect("only handle");
        bytes[..HEADER].copy_from_slice(header.as_bytes());
        bytes[HEADER..HEADER + body.len()].copy_from_slice(body);
        self.requests.push_back((message, client));
        self.prepare(io);
        Ok(())
    }

    /// At the primary: turns queued requests into prepares while the
    /// pipeline has room, and sends each to the WAL and the backups.
    fn prepare<I: Io>(&mut self, io: &mut I) {
        // The WAL overwrites no op after the durable checkpoint: the next op
        // waits for the next checkpoint (document 01 section 7).
        while self.is_primary()
            && self.pipeline.len() < PIPELINE
            && !self.requests.is_empty()
            && self.room(self.op + 1)
        {
            // No timestamp without a clock a replication quorum agrees with.
            let Ok(now) = self.clock.realtime_synchronized(&*io, self.quorum()) else {
                break;
            };
            let (mut message, client) = self.requests.pop_front().expect("not empty");
            let request = *Header::decode(message.bytes()).expect("a checked request");
            let size = request.size.get() as usize;
            let mut header = self.header(Command::Prepare);
            header.parent = self.parent.into();
            header.client = request.client;
            header.request = request.request;
            header.operation = request.operation;
            header.op = (self.op + 1).into();
            header.commit = self.commit_max.into();
            let timestamp = self.timestamp.max(now).max(self.floor);
            self.floor = timestamp;
            header.timestamp = timestamp.into();
            let bytes = message.bytes_mut().expect("only handle");
            header.seal(&bytes[HEADER..size]);
            bytes[..HEADER].copy_from_slice(header.as_bytes());
            bytes[size..size.next_multiple_of(SECTOR)].fill(0);
            assert!(self.commit_max + (PIPELINE as u64) > self.op);
            self.push(&header, message.clone(), client);
            match self.ring_next() {
                Some(next) if self.ring => {
                    self.pipeline.back_mut().expect("pushed").fallback = RING_FALLBACK_TICKS;
                    self.send(io, next, &message);
                }
                _ => self.broadcast(io, &message),
            }
        }
        self.append(io);
    }

    /// Adds the prepare in `message`, whose header is `header`, to the log.
    fn push(&mut self, header: &Header, message: Message, client: Option<Connection>) {
        let op = header.op.get();
        assert_eq!(op, self.op + 1, "prepares extend the log in op order");
        assert_eq!(header.parent.get(), self.parent, "and its hash chain");
        // A repaired prepare is taken only if its checksum is the one the
        // chain requires: the header of its op in the log, or in the log
        // being installed.
        let required = if self.installing() {
            self.target_header(op).copied()
        } else {
            self.log_header(op)
        };
        assert!(
            required.is_none_or(|h| h.checksum == header.checksum),
            "op {op} is taken with another checksum than its header's"
        );
        assert!(self.pipeline.len() < PIPELINE);
        // The slot now holds this op.
        self.set_faulty(op, false);
        self.op = op;
        self.parent = header.checksum.get();
        let body = &message.bytes()[HEADER..header.size.get() as usize];
        self.timestamp = header.timestamp.get() + self.events(header, body);
        self.pipeline.push_back(Entry {
            op,
            message,
            acks: 0,
            client,
            fallback: 0,
        });
        // Headers of ops held are read from the prepares.
        while self.log_headers.front().is_some_and(|h| h.op.get() <= op) {
            self.log_headers.pop_front();
        }
    }

    /// Whether the WAL may take op `op`: it overwrites no op after the
    /// durable checkpoint.
    fn room(&self, op: u64) -> bool {
        op <= self.checkpoint_op + SLOTS
    }

    /// Whether this replica is a new primary that selected the log to
    /// install and has not installed it yet.
    fn installing(&self) -> bool {
        self.status == Status::ViewChange
            && self.log_view < self.view
            && self.primary() == self.config.replica
            && self.target_key.is_some()
    }

    /// Repair made progress: the next request goes out without waiting.
    fn progress(&mut self) {
        self.repair_sent = false;
        self.repair.stop();
    }

    /// A prepare. A backup in status normal accepts the next one, from the
    /// primary of its view or named by its log's headers, writes it and
    /// acknowledges it once durable, and learns commit_max from the primary
    /// of its view. A new primary takes the next prepare of the log it
    /// installs. Any replica takes a copy of a prepare whose slot a read
    /// found damaged, and writes it again. A prepare that comes from repair
    /// is the original message, whoever relays it.
    fn on_prepare<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let current = self.is_from_primary(header);
        if !current {
            self.behind(io, header);
        }
        let op = header.op.get();
        let checksum = header.checksum.get();
        if self.is_faulty(op) && self.checksum_at(op) == Some(checksum) {
            return self.rewrite(io, header, body);
        }
        if self.installing() {
            // The next op of the log selected, on its chain.
            let named = self
                .target_header(op)
                .is_some_and(|h| h.checksum.get() == checksum);
            if named && op == self.op + 1 && header.parent.get() == self.parent {
                self.take(io, header, body);
                self.advance(io);
            }
            return;
        }
        if self.status != Status::Normal || self.is_primary() {
            return;
        }
        if current {
            self.commit_max = self.commit_max.max(header.commit.get());
            self.lags(self.commit_max.max(header.op.get()));
            // Executing first makes room for this prepare.
            self.execute(io);
        }
        // The new primary sends again, unchanged, the prepares of earlier
        // views that its log kept; repair brings any the headers name. A
        // prepare whose op the headers name must be the one they name.
        let named = self
            .log_header(op)
            .filter(|_| op > self.op)
            .map(|h| h.checksum.get() == checksum);
        // A repair answer is not forwarded: it is no prepare of the ring's.
        let forward = current && op > self.op && op > self.asked && named != Some(false);
        if op <= self.op {
            // A resend or a duplicate: acknowledge again what is durable.
            // This log is a prefix of the primary's, so whoever sent it, a
            // prepare this replica holds is the primary's at that op. Up to
            // the checkpoint its log starts from, it holds none.
            let held = self.log_start < op && op <= self.durable;
            if held && self.checksum_at(op) == Some(checksum) {
                self.acknowledge(io, op);
            }
        } else if named == Some(false) || !current && named.is_none() {
            // Not of this view's log.
        } else if op > self.op + 1 || header.parent.get() != self.parent {
            self.gaps += 1;
            let head = self.log_op();
            if current && op == head + 1 && self.log_checksum(head) == Some(header.parent.get()) {
                // The primary's log goes on from the headers held: note it,
                // repair brings the prepares before it.
                if self.log_headers.len() < LOG_HEADERS_MAX {
                    self.log_headers.push_back(*header);
                }
            } else if current && op > head {
                self.stale = true;
            }
        } else {
            self.take(io, header, body);
        }
        if forward {
            self.forward(io, header, body);
        }
    }

    /// The next replica of the ring of this view, which starts at its
    /// primary and goes up by index; none after the last backup.
    fn ring_next(&self) -> Option<u8> {
        let next = (self.config.replica + 1) % self.replica_count();
        (next != self.primary()).then_some(next)
    }

    /// In ring replication: hands a prepare of the primary that this backup
    /// did not hold to the next replica of the ring, whether it took it or
    /// not, so that the replicas after it still receive it.
    fn forward<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let Some(next) = self.ring_next().filter(|_| self.ring) else {
            return;
        };
        // The pipeline holds the prepare once taken.
        let taken = (self.index(header.op.get())).map(|i| self.pipeline[i].message.clone());
        if let Some(message) = taken.or_else(|| self.copy(header, body)) {
            self.send(io, next, &message);
        }
    }

    /// The prepare `header` and `body` in a buffer of the pool, with zeros
    /// to the end of its sector, if one is free.
    fn copy(&self, header: &Header, body: &[u8]) -> Option<Message> {
        let mut message = self.pool.acquire()?;
        let size = header.size.get() as usize;
        let bytes = message.bytes_mut().expect("only handle");
        bytes[..HEADER].copy_from_slice(header.as_bytes());
        bytes[HEADER..size].copy_from_slice(body);
        bytes[size..size.next_multiple_of(SECTOR)].fill(0);
        Some(message)
    }

    /// Adds the prepare `header` and `body` to the log, if the pipeline and
    /// the pool have room, hands it to the WAL and executes what it allows.
    /// Otherwise it is dropped: the primary sends it again, or repair asks
    /// again.
    fn take<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let asking = matches!(self.sync, Some(Sync::Asking | Sync::Adopting(_)));
        let full = self.pipeline.len() == PIPELINE || !self.room(header.op.get());
        if full || asking {
            if full && self.status == Status::Normal && !self.is_primary() {
                self.refused += 1;
            }
            return;
        }
        let Some(message) = self.copy(header, body) else {
            return;
        };
        let op = header.op.get();
        self.push(header, message, None);
        self.append(io);
        self.unavailable_peers = 0;
        if op == self.asked {
            self.repaired += 1;
            self.progress();
        } else if op < self.asked && self.repair_sent {
            // An answer to a catch-up with more in flight: the peer
            // answers, so it keeps its time.
            self.repaired += 1;
            self.repair.start(io.monotonic());
        }
        self.execute(io);
    }

    /// Writes again the prepare of a slot a read found damaged.
    fn rewrite<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        // A sync adopting a checkpoint drops the slot with the log, and
        // moves the WAL's head once nothing is in flight.
        if matches!(self.sync, Some(Sync::Adopting(_))) {
            return;
        }
        let Some(message) = self.copy(header, body) else {
            return;
        };
        // A rewrite or an append in flight refuses it; repair asks again.
        if self.wal.rewrite(io, message).is_ok() {
            self.progress();
        }
    }

    /// At the primary: a backup holds a prepare durably.
    fn on_prepare_ok<I: Io>(&mut self, io: &mut I, header: &Header) {
        if !self.is_primary() || header.view.get() != self.view {
            return;
        }
        if let Some(i) = self.index(header.op.get())
            && header.replica != self.config.replica
        {
            self.pipeline[i].acks |= 1 << header.replica;
            self.commit(io);
        }
    }

    /// Hands the prepares not yet in the WAL to it, in op order, as far as
    /// it takes them; none while a sync adopts a checkpoint, which drops
    /// them.
    fn append<I: Io>(&mut self, io: &mut I) {
        let adopting = matches!(self.sync, Some(Sync::Adopting(_)));
        while self.appended < self.op && !adopting {
            let i = self.index(self.appended + 1).expect("held until appended");
            let message = self.pipeline[i].message.clone();
            if self.wal.append(io, message).is_err() {
                return; // Retried after a completion or on the next tick.
            }
            self.appended += 1;
        }
    }

    /// The WAL made every op up to `op` durable.
    fn on_durable<I: Io>(&mut self, io: &mut I, op: u64) {
        assert!(self.durable < op && op <= self.appended);
        let from = self.durable + 1;
        self.durable = op;
        if self.is_primary() {
            let me = 1 << self.config.replica;
            for entry in self.pipeline.iter_mut().filter(|e| e.op <= op) {
                entry.acks |= me;
            }
            self.commit(io);
        } else if self.status == Status::Normal {
            for op in from..=op {
                self.acknowledge(io, op);
            }
        }
    }

    /// Sends prepare_ok for op `op` to the primary.
    fn acknowledge<I: Io>(&mut self, io: &mut I, op: u64) {
        // Invariant 6: a replica acknowledges only a prepare it holds durably.
        assert!(
            op <= self.durable,
            "op {op} is acknowledged before it is durable"
        );
        assert_ne!(
            self.status,
            Status::RecoveringHead,
            "an uncertain head acknowledges nothing"
        );
        // Its WAL holds no prepare up to the checkpoint its log starts from,
        // the one it adopted by state sync or restarted from.
        assert!(
            op > self.log_start,
            "op {op} is acknowledged, at or before the checkpoint the log starts from"
        );
        self.acknowledged = self.acknowledged.max(op);
        let mut header = self.header(Command::PrepareOk);
        header.op = op.into();
        if let Some(message) = self.message(&mut header) {
            self.send(io, self.primary(), &message);
        }
    }

    /// At the primary: commits, in op order, the prepares a replication
    /// quorum holds, then executes them.
    fn commit<I: Io>(&mut self, io: &mut I) {
        while let Some(i) = self.index(self.commit_max + 1)
            && self.replicated(&self.pipeline[i])
        {
            self.commit_max += 1;
        }
        self.execute(io);
        self.prepare(io);
    }

    /// Executes, in op order, every committed op this replica holds, and
    /// at the primary replies to each; then lets go of the prepares that
    /// are executed and in the WAL.
    fn execute<I: Io>(&mut self, io: &mut I) {
        while self.commit_min < self.commit_max.min(self.op)
            && !self.grid.writing()
            && self.checkpointing.is_none()
            && self.sync.is_none()
        {
            let op = self.commit_min + 1;
            let held = self.index(op);
            // An op before the prepares held, after a restart, is read from
            // the WAL: replay.
            if held.is_none() && !self.is_loaded(op) {
                if !self.is_faulty(op) {
                    self.load(io, op); // A damaged slot waits for repair.
                }
                return;
            }
            let (Some(mut reply), Some(block)) = (self.pool.acquire(), self.pool.acquire()) else {
                return; // Retried on the next tick.
            };
            let primary = self.is_primary();
            let (message, client) = match held {
                Some(i) => {
                    let entry = &self.pipeline[i];
                    assert_eq!(entry.op, op, "ops are executed once each, in op order");
                    // The primary never executes, and so never replies,
                    // before a replication quorum holds the op, in its view
                    // or an earlier one.
                    assert!(
                        !primary || op <= self.view_commit || self.replicated(entry),
                        "op {op} is not replicated"
                    );
                    (entry.message.clone(), entry.client)
                }
                None => {
                    // A primary holds every op its view has not committed.
                    assert!(!primary || op <= self.view_commit, "op {op} is not held");
                    (self.loaded.take().expect("loaded").1, None)
                }
            };
            let header = *Header::decode(message.bytes()).expect("sealed");
            let body = &message.bytes()[HEADER..header.size.get() as usize];
            let timestamp = header.timestamp.get();
            // Invariant 5: the op's events come after every event executed
            // before them, each at its own timestamp.
            assert!(
                timestamp >= self.executed_timestamp,
                "op {op} has timestamp {timestamp}, below {} of the op before",
                self.executed_timestamp
            );
            self.executed_timestamp = timestamp + self.events(&header, body);
            let len = self.state_machine.execute(
                op,
                timestamp,
                header.operation().expect("checked"),
                body,
                &mut reply.bytes_mut().expect("only handle")[HEADER..],
            );
            self.commit_min = op;
            // A replayed op was committed in an earlier view; its client
            // had the reply from that view's primary, or retries.
            if primary && held.is_some() {
                self.reply(io, &header, reply, len, client);
            }
            self.grid_write(io, block);
            if op.is_multiple_of(CHECKPOINT_INTERVAL) {
                // Every replica checkpoints at the same ops, and executes
                // nothing more until the checkpoint is durable.
                self.checkpointing = Some(Checkpointing {
                    header,
                    step: CheckpointStep::Root { submitted: false },
                });
                self.take_checkpoint(io);
            }
        }
        while let Some(entry) = self.pipeline.front()
            && entry.op <= self.commit_min.min(self.appended)
        {
            self.pipeline.pop_front();
        }
    }

    /// Whether the prepare read from the WAL for this replica is op `op` of
    /// its log: a read that a truncation overtook is not.
    fn is_loaded(&self, op: u64) -> bool {
        self.loaded.as_ref().is_some_and(|(o, message)| {
            let checksum = Header::decode(message.bytes())
                .expect("read whole")
                .checksum;
            *o == op && self.checksum_at(op) == Some(checksum.get())
        })
    }

    /// Reads op `op` of the log from the WAL for this replica, unless a read
    /// for it is in flight. A read that finds the slot damaged marks it
    /// faulty, and repair writes it again from a peer's copy.
    fn load<I: Io>(&mut self, io: &mut I, op: u64) {
        let me = usize::from(self.config.replica);
        if self.serving[me].is_empty() && op <= self.op {
            self.loaded = None;
            if let Some(buffer) = self.pool.acquire()
                && self.wal.read(io, op, buffer).is_ok()
            {
                self.serving[me].push_back((op, None));
            }
        }
    }

    /// Whether the pipeline holds every op of the log not known committed,
    /// as a primary needs to commit them in its view. A restarted replica
    /// holds none, and reads them from the WAL with [`Replica::fill`].
    fn filled(&self) -> bool {
        match self.pipeline.front() {
            Some(entry) => entry.op <= self.commit_max + 1,
            None => self.op <= self.commit_max,
        }
    }

    /// Reads from the WAL the op of the log just before the pipeline, to
    /// hold it again, until the pipeline is [`Replica::filled`]; takes the
    /// prepare once read.
    fn fill<I: Io>(&mut self, io: &mut I) {
        if self.filled() {
            return;
        }
        let op = self.pipeline.front().map_or(self.op, |e| e.op - 1);
        if !self.is_loaded(op) {
            if !self.is_faulty(op) {
                self.load(io, op); // A damaged slot waits for repair.
            }
            return;
        }
        assert!(self.pipeline.len() < PIPELINE, "the ops not committed fit");
        let (_, message) = self.loaded.take().expect("loaded");
        self.pipeline.push_front(Entry {
            op,
            message,
            acks: 0,
            client: None,
            fallback: 0,
        });
    }

    /// Sends the reply to `prepare`, whose body of `len` bytes is in
    /// `reply`, on the connection the request came on.
    fn reply<I: Io>(
        &mut self,
        io: &mut I,
        prepare: &Header,
        mut reply: Message,
        len: u32,
        client: Option<Connection>,
    ) {
        let entry = &self.pipeline[self.index(prepare.op.get()).expect("held")];
        assert!(
            entry.op <= self.view_commit || self.replicated(entry),
            "a reply follows a replication quorum"
        );
        self.replies += 1;
        let Some(connection) = client else { return };
        let mut header = self.header(Command::Reply);
        header.client = prepare.client;
        header.request = prepare.request;
        header.operation = prepare.operation;
        header.op = prepare.op;
        header.commit = self.commit_max.into();
        header.timestamp = prepare.timestamp;
        let bytes = reply.bytes_mut().expect("only handle");
        header.seal(&bytes[HEADER..HEADER + len as usize]);
        bytes[..HEADER].copy_from_slice(header.as_bytes());
        let Some(inbound) = self.inbound.iter_mut().find(|c| c.connection == connection) else {
            return; // The client is gone.
        };
        // shortcut: one reply in flight per connection, and a reply made
        // while one is in flight is dropped; client sessions (T2.2.9) keep
        // replies for the client's retry.
        if !inbound.sending {
            let tag = tag(T_REPLY, connection.0);
            let size = header.size.get();
            inbound.sending = io.send(tag, connection, size, reply).is_ok();
        }
    }

    /// Sends the view hint on the client connection `connection`: a pong
    /// with no body whose `view` is this replica's, in status normal; the
    /// primary is `view mod replica_count`. A client reads only `view`.
    fn hint<I: Io>(&mut self, io: &mut I, connection: Connection) {
        assert_eq!(self.status, Status::Normal);
        let Some(i) = self.inbound.iter().position(|c| c.connection == connection) else {
            return; // The client is gone.
        };
        // shortcut: as for replies, one message in flight per connection,
        // and a hint made while one is in flight is dropped; the client's
        // retry (T4.3.2) finds the primary then.
        if self.inbound[i].sending {
            return;
        }
        let mut header = self.header(Command::Pong);
        let Some(message) = self.message(&mut header) else {
            return;
        };
        let (tag, size) = (tag(T_REPLY, connection.0), header.size.get());
        self.inbound[i].sending = io.send(tag, connection, size, message).is_ok();
    }

    /// The timestamps the prepare `header` with `body` takes: its batch
    /// size, at least one.
    fn events(&self, header: &Header, body: &[u8]) -> u64 {
        let operation = header.operation().expect("checked");
        let events = self.state_machine.events(operation, body).max(1);
        // A restarted replica bounds its last op's events by its size.
        assert!(
            events <= u64::from(header.size.get()),
            "an event takes at least a byte"
        );
        events
    }

    fn on_heartbeat<I: Io>(&mut self, io: &mut I, now: u64) {
        assert!(self.is_primary());
        // A primary whose clock is outside the interval the others agree on
        // steps down: it falls silent, so that its backups suspect it.
        let synchronized = self.clock.realtime_synchronized(&*io, self.quorum());
        if synchronized == Err(Unsynchronized::Outside) {
            self.heartbeat.start(now);
            return;
        }
        let mut header = self.header(Command::Commit);
        header.commit = self.commit_max.into();
        if let Some(message) = self.message(&mut header) {
            self.broadcast(io, &message);
        }
        // Prepares lost on the way, or refused for lack of room, go again,
        // to each backup that has nothing queued still on its way; in ring
        // replication, once the ring had its time.
        for i in 0..self.pipeline.len() {
            if self.pipeline[i].fallback > 0 {
                continue;
            }
            let (message, acks) = (self.pipeline[i].message.clone(), self.pipeline[i].acks);
            for r in 0..self.replica_count() {
                let idle = self.links[usize::from(r)].queue.is_empty();
                if acks & 1 << r == 0 && r != self.config.replica && idle {
                    self.send(io, r, &message);
                }
            }
        }
        // Periodic, so no backoff.
        self.heartbeat.start(now);
    }

    /// At the primary of ring replication, on each tick: a prepare that the
    /// ring did not bring to a replication quorum less the primary within
    /// [`RING_FALLBACK_TICKS`] goes directly to each backup that has not
    /// acknowledged it. One the backups brought there waits on the primary's
    /// own write, or an earlier op, and goes again only on the heartbeat. A
    /// primary whose clock is outside the interval stays silent, as on its
    /// heartbeat.
    fn fall_back<I: Io>(&mut self, io: &mut I) {
        if !self.is_primary()
            || self.clock.realtime_synchronized(&*io, self.quorum()) == Err(Unsynchronized::Outside)
        {
            return;
        }
        let (me, quorum) = (1 << self.config.replica, self.quorum());
        for i in 0..self.pipeline.len() {
            let entry = &mut self.pipeline[i];
            if entry.fallback == 0 {
                continue;
            }
            entry.fallback -= 1;
            let backups = (entry.acks & !me).count_ones();
            if entry.fallback > 0 || entry.op <= self.commit_max || backups + 1 >= quorum {
                continue;
            }
            let (message, acks) = (entry.message.clone(), entry.acks);
            for r in 0..self.replica_count() {
                if acks & 1 << r == 0 && r != self.config.replica {
                    self.send(io, r, &message);
                }
            }
        }
    }

    /// A backup heard nothing from its primary, or a view change did not
    /// complete: it votes for the next view, or the latest one voted for.
    fn on_suspicion<I: Io>(&mut self, io: &mut I) {
        assert_ne!(self.status, Status::RecoveringHead, "it never votes");
        self.voting = true;
        self.vote(io, self.vote_view.max(self.view + 1));
    }

    /// Votes for view `view` with start_view_change (`Vote` in the model).
    fn vote<I: Io>(&mut self, io: &mut I, view: u32) {
        assert!(view > self.view);
        if view > self.vote_view {
            self.vote_view = view;
            self.votes = 0;
        }
        self.votes |= 1 << self.config.replica;
        let mut header = self.header(Command::StartViewChange);
        header.view = view.into();
        if let Some(message) = self.message(&mut header) {
            self.broadcast(io, &message);
        }
        self.join_on_votes(io);
    }

    /// A vote: counted for the latest view voted for. A replica that votes
    /// itself follows a vote for a later view, so that voters meet on one.
    fn on_start_view_change<I: Io>(&mut self, io: &mut I, header: &Header) {
        let view = header.view.get();
        if view <= self.view || view < self.vote_view {
            return;
        }
        // A replica votes for the view after its own, and voters follow
        // later votes, so a vote for a view past the next one started at a
        // replica of the view before it. A view-change quorum joined that
        // view, so this one can commit nothing more: join it.
        if view > self.view + 1 {
            self.join(io, view - 1);
        }
        if view > self.vote_view {
            self.vote_view = view;
            self.votes = 0;
        }
        self.votes |= 1 << header.replica;
        if self.voting && self.votes & 1 << self.config.replica == 0 {
            self.vote(io, view);
        } else {
            self.join_on_votes(io);
        }
    }

    /// Joins the view voted for once a view-change quorum voted for it.
    fn join_on_votes<I: Io>(&mut self, io: &mut I) {
        if self.vote_view > self.view && self.votes.count_ones() >= self.view_quorum() {
            self.join(io, self.vote_view);
        }
    }

    /// Takes view `view` in status view_change (`JoinView` in the model):
    /// stops taking the old view's prepares, and sends do_view_change once
    /// the view is durable.
    fn join<I: Io>(&mut self, io: &mut I, view: u32) {
        assert!(view > self.view);
        self.view = view;
        self.status = Status::ViewChange;
        self.voting = false;
        self.dvc_sent = false;
        for dvc in &mut self.dvcs {
            dvc.present = false;
        }
        self.start_view = None;
        self.target.clear();
        self.target_key = None;
        self.nack = (0, 0, 0);
        self.stale = false;
        self.progress();
        self.requests.clear();
        for entry in &mut self.pipeline {
            entry.acks = 0;
            entry.client = None;
        }
        self.arm(io.monotonic());
        self.advance(io);
    }

    /// Takes the next step of a view change that its inputs allow: makes the
    /// view state durable, sends do_view_change, installs or adopts a log,
    /// and starts the view once that log is durable.
    fn advance<I: Io>(&mut self, io: &mut I) {
        self.persist(io);
        if self.status == Status::RecoveringHead {
            self.adopt(io);
        }
        if self.status != Status::ViewChange {
            return;
        }
        self.adopt(io);
        let durable = &self.superblock.record().expect("formatted").vsr;
        if durable.view == self.view && !self.dvc_sent && self.log_view < self.view {
            self.dvc_sent = true;
            self.send_do_view_change(io);
        }
        if self.primary() == self.config.replica {
            self.install(io);
        }
        let durable = &self.superblock.record().expect("formatted").vsr;
        if self.log_view == self.view && (durable.view, durable.log_view) == (self.view, self.view)
        {
            self.start(io);
        }
    }

    /// Writes view, log_view and the installed log's headers to the
    /// superblock, if they changed and no update is in flight.
    fn persist<I: Io>(&mut self, io: &mut I) {
        let record = self.superblock.record().expect("formatted");
        if self.persisting || (record.vsr.view, record.vsr.log_view) == (self.view, self.log_view) {
            return;
        }
        let mut record = record.clone();
        record.sequence += 1;
        record.vsr.view = self.view;
        record.vsr.log_view = self.log_view;
        record.vsr.headers.clear();
        for op in self.window(self.log_op()) {
            let Some(h) = self.log_header(op) else {
                panic!(
                    "the log's last headers are held: replica {} lacks the header of op {op}, \
                     log {}..={} then headers {:?}..={:?}, status {:?}, sync {}",
                    self.config.replica,
                    self.log_start,
                    self.op,
                    self.log_headers.front().map(|h| h.op.get()),
                    self.log_headers.back().map(|h| h.op.get()),
                    self.status,
                    self.sync.is_some(),
                );
            };
            record
                .vsr
                .headers
                .push(h.as_bytes().try_into().expect("a header"));
        }
        self.superblock.update(io, record);
        self.persisting = true;
    }

    /// The next step of the checkpoint being taken (document 01 section 7):
    /// once the op's own block is written, the state's root block; once
    /// that is written, and no other superblock update is in flight, the
    /// superblock update that names it with the checkpoint op and its
    /// header. The update makes every block written before it durable, as
    /// its first copy is made durable before the second is written.
    fn take_checkpoint<I: Io>(&mut self, io: &mut I) {
        let Some(c) = &self.checkpointing else {
            return;
        };
        match c.step {
            CheckpointStep::Root { submitted: false } if !self.grid.writing() => {
                let Some(buffer) = self.pool.acquire() else {
                    return; // Retried on the next tick.
                };
                let step = match self.grid_root(io, buffer) {
                    true => CheckpointStep::Root { submitted: true },
                    // A state with nothing to restore names no block.
                    false => CheckpointStep::Superblock {
                        root: Reference::default(),
                        submitted: false,
                    },
                };
                self.checkpointing.as_mut().expect("taken").step = step;
                self.take_checkpoint(io);
            }
            CheckpointStep::Superblock {
                root,
                submitted: false,
            } if !self.persisting => {
                let op = c.header.op.get();
                assert_eq!(op, self.commit_min, "a checkpoint follows its op");
                let mut record = self.superblock.record().expect("open").clone();
                record.sequence += 1;
                record.vsr.commit_op = op;
                record.vsr.checkpoint_op = op;
                let header = c.header.as_bytes().try_into().expect("a header");
                record.vsr.checkpoint_header = Some(header);
                record.checkpoint = superblock::Checkpoint {
                    manifest: root,
                    // shortcut: the state's root alone; the forest (T2.3.1)
                    // names its free set and client session table too.
                    ..superblock::Checkpoint::default()
                };
                self.superblock.update(io, record);
                self.persisting = true;
                self.checkpointing.as_mut().expect("taken").step = CheckpointStep::Superblock {
                    root,
                    submitted: true,
                };
            }
            _ => {}
        }
    }

    /// The state's root block of the checkpoint being taken is written.
    pub(super) fn checkpoint_written<I: Io>(&mut self, io: &mut I, root: Reference) {
        let c = self.checkpointing.as_mut().expect("a checkpoint is taken");
        assert_eq!(c.step, CheckpointStep::Root { submitted: true });
        c.step = CheckpointStep::Superblock {
            root,
            submitted: false,
        };
        self.take_checkpoint(io);
    }

    /// A superblock update finished: a checkpoint's, or a sync's adoption of
    /// one, makes it the durable checkpoint.
    fn checkpoint_durable<I: Io>(&mut self, io: &mut I) {
        let durable = self.superblock.record().expect("open").vsr.checkpoint_op;
        if let Some(c) = &self.checkpointing
            && let CheckpointStep::Superblock {
                submitted: true, ..
            } = c.step
        {
            assert_eq!(
                durable,
                c.header.op.get(),
                "the update was the checkpoint's"
            );
            self.checkpointing = None;
            self.checkpoint_op = durable;
            // The WAL may now overwrite every op up to it.
            self.wal.checkpointed(durable);
            self.execute(io);
            self.prepare(io);
        } else if let Some(Sync::Adopting(named)) = self.sync
            && let Some(target) = self.answers[named.trailing_zeros() as usize]
            && durable == target.header.op.get()
        {
            self.adopted(io, target);
        }
    }

    /// Pings every other replica with the monotonic clock, for a pong with
    /// its wall clock (document 02 section 6), once the view is durable.
    fn send_ping<I: Io>(&mut self, io: &mut I) {
        let now = io.monotonic();
        self.ping.start(now);
        if !self.view_durable() {
            return; // The next ping goes.
        }
        let mut header = self.header(Command::Ping);
        header.op = now.into();
        if let Some(message) = self.message(&mut header) {
            self.broadcast(io, &message);
        }
    }

    /// Answers a ping with the monotonic clock it carries and the wall clock.
    fn on_ping<I: Io>(&mut self, io: &mut I, header: &Header) {
        if header.replica == self.config.replica || !self.view_durable() {
            return;
        }
        let mut pong = self.header(Command::Pong);
        pong.op = header.op;
        pong.timestamp = clock::pong_realtime(&*io).into();
        if let Some(message) = self.message(&mut pong) {
            self.send(io, header.replica, &message);
        }
    }

    /// Sends do_view_change to the new primary, or records it there.
    fn send_do_view_change<I: Io>(&mut self, io: &mut I) {
        if self.status != Status::ViewChange || !self.dvc_sent || self.log_view == self.view {
            return;
        }
        let durable = &self.superblock.record().expect("formatted").vsr;
        assert_eq!(
            (durable.view, durable.log_view),
            (self.view, self.log_view),
            "do_view_change stands on a durable view and log_view"
        );
        self.sent_log_view = self.sent_log_view.max(self.log_view);
        let me = usize::from(self.config.replica);
        if self.primary() == self.config.replica && self.dvcs[me].present {
            // Its own is recorded once: installing changes its log.
            return;
        }
        let mut header = self.header(Command::DoViewChange);
        header.op = self.log_op().into();
        header.commit = self.commit_max.into();
        let prefix = [u64::from(self.log_view), self.durable, self.faulty_bits()];
        let ops = self.window(self.log_op());
        let Some(message) = self.headers_message(&mut header, &prefix, ops) else {
            return; // Sent again on the next heartbeat.
        };
        if self.primary() == self.config.replica {
            let size = header.size.get() as usize;
            self.on_do_view_change(io, &header, &message.bytes()[HEADER..size]);
        } else {
            self.send(io, self.primary(), &message);
        }
    }

    /// A message of `header`'s command whose body is the words of `prefix`
    /// and then the log's headers of `ops`; `header` is sealed. `None`
    /// without a free buffer.
    fn headers_message(
        &self,
        header: &mut Header,
        prefix: &[u64],
        ops: RangeInclusive<u64>,
    ) -> Option<Message> {
        let mut message = self.pool.acquire()?;
        let bytes = message.bytes_mut().expect("only handle");
        let mut at = HEADER;
        for word in prefix {
            bytes[at..at + 8].copy_from_slice(&word.to_le_bytes());
            at += 8;
        }
        for k in ops {
            // Before the log, a header of the WAL the caller chained to it.
            let wal = || (k < self.log_start).then(|| self.wal.header_of(k).copied());
            let h = (self.log_header(k).or_else(|| wal().flatten()))
                .expect("the log's headers are held");
            bytes[at..at + HEADER].copy_from_slice(h.as_bytes());
            at += HEADER;
        }
        header.seal(&bytes[HEADER..at]);
        bytes[..HEADER].copy_from_slice(header.as_bytes());
        Some(message)
    }

    /// At the new primary: a do_view_change of its view. One of a later
    /// view means a view-change quorum left the old one, so it joins.
    fn on_do_view_change<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let view = header.view.get();
        if view > self.view {
            self.join(io, view);
        }
        let new_primary = self.primary() == self.config.replica;
        if view != self.view || self.status != Status::ViewChange || !new_primary {
            return;
        }
        if self.log_view == self.view {
            return; // Installed already.
        }
        let word = |i: usize| {
            let bytes = body.get(i * 8..i * 8 + 8)?;
            Some(u64::from_le_bytes(bytes.try_into().expect("eight bytes")))
        };
        let (Some(log_view), Some(durable), Some(faulty)) = (word(0), word(1), word(2)) else {
            self.dropped[Dropped::Invalid as usize] += 1;
            return;
        };
        let op = header.op.get();
        let dvc = &mut self.dvcs[usize::from(header.replica)];
        let valid = log_view < u64::from(view)
            && durable <= op
            && sent(op, &body[DVC_PREFIX..])
                .is_some_and(|ops| parse_headers(&body[DVC_PREFIX..], ops, &mut dvc.headers));
        if !valid {
            dvc.present = false;
            self.dropped[Dropped::Invalid as usize] += 1;
            return;
        }
        dvc.present = true;
        dvc.log_view = u32::try_from(log_view).expect("below the view");
        dvc.op = op;
        dvc.commit = header.commit.get();
        dvc.durable = durable;
        dvc.faulty = faulty;
        self.advance(io);
    }

    /// At the new primary, with a view-change quorum of do_view_change
    /// messages, its own among them (`InstallLog` and `Truncate` in the
    /// model): takes the log with the highest (log_view, op), keeping the
    /// ops of its own that agree with it and dropping the rest. It installs
    /// that log once it holds every prepare of it, which repair brings, or
    /// once a nack quorum lets it truncate the first op it lacks and every
    /// later one.
    fn install<I: Io>(&mut self, io: &mut I) {
        if self.log_view == self.view || !self.dvcs[usize::from(self.config.replica)].present {
            return;
        }
        let present = || self.dvcs.iter().filter(|d| d.present);
        if present().count() < self.view_quorum() as usize {
            return;
        }
        let (from, best) = self
            .dvcs
            .iter()
            .enumerate()
            .filter(|(_, d)| d.present)
            .max_by_key(|(_, d)| (d.log_view, d.op))
            .expect("a quorum is not empty");
        let key = (best.log_view, best.op);
        // The primary that prepared the log's last op had committed every op
        // `PIPELINE` before it: a restarted replica's commit may be older.
        let commit = present()
            .map(|d| d.commit)
            .max()
            .expect("a quorum is not empty")
            .max(self.commit_max)
            .max(key.1.saturating_sub(PIPELINE as u64));
        if self.target_key != Some(key) {
            // The first log of the highest (log_view, op): only a higher
            // one replaces it. An interrupted install can report another
            // log of equal (log_view, op); either is safe (models/vsr,
            // Vsr3EarlyDrop).
            self.target.clear();
            self.target.extend_from_slice(&best.headers);
            self.target_key = Some(key);
            self.target_from = u8::try_from(from).expect("a replica index");
        }
        let end = key.1;
        let Some(agree) = self.agree(&self.target) else {
            return self.blocked(); // Repair brings the headers to check against.
        };
        // Own ops past `agree` are not in the selected log, so were never
        // committed: drop them, so that the log's prepares can follow.
        if agree < self.op {
            if !self.truncate_ready(agree) {
                return; // The WAL finishes its appends first.
            }
            self.truncate(agree);
            // Its headers past the cut chain on ops never committed.
            self.log_headers.clear();
        }
        // So do its headers from the first the selected log names with
        // another checksum: dropped, so that the log's headers still chain
        // once repair brings the selected log's prepares.
        let kept = self
            .log_headers
            .iter()
            .take_while(|h| {
                self.target_header(h.op.get())
                    .is_none_or(|t| t.checksum == h.checksum)
            })
            .count();
        self.log_headers.truncate(kept);
        if self
            .window(self.log_op())
            .any(|op| self.log_header(op).is_none())
        {
            // The cut left a gap among the log's last headers: the selected
            // log's headers past its prepares take their place. That log
            // holds every committed op and its last headers whole, so a log
            // reported or persisted with them loses no committed op.
            let op = self.op;
            self.log_headers.clear();
            self.log_headers
                .extend(self.target.iter().filter(|h| h.op.get() > op));
        }
        // This log is now a prefix of the selected one, which holds every
        // committed op: execute those it holds.
        self.commit_max = self.commit_max.max(commit);
        self.execute(io);
        // Ops of the selected log after `agree` to truncate.
        let mut cut = None;
        if agree < end {
            let Some(next) = self.target_header(agree + 1) else {
                return self.blocked(); // Repair brings the headers before them.
            };
            let checksum = next.checksum.get();
            let nacked = |(r, d): (usize, &Dvc)| {
                d.present && d.nacks(agree + 1, checksum)
                    || self.nack.2 & 1 << r != 0
                        && self.nack.0 == agree + 1
                        && self.nack.1 == checksum
            };
            let nacks = self.dvcs.iter().enumerate().filter(|&x| nacked(x)).count();
            // A committed op has no nack quorum; never truncate one.
            if nacks < self.nack_quorum() as usize || agree < commit {
                return self.blocked(); // Repair brings the prepare.
            }
            cut = Some(agree + 1);
        }
        let dropped: Vec<(u64, u128)> = match cut {
            Some(from) => self
                .target
                .iter()
                .filter(|h| h.op.get() >= from)
                .map(|h| (h.op.get(), h.checksum.get()))
                .collect(),
            None => Vec::new(),
        };
        if !self.filled() {
            // A restarted replica reads the ops it will commit from its WAL.
            return self.fill(io);
        }
        for (op, checksum) in dropped {
            self.record_truncated(op, checksum);
        }
        self.log_headers.clear();
        self.log_view = self.view;
        assert!(
            self.commit_max <= self.op,
            "the new primary holds every committed op"
        );
        self.persist(io);
    }

    /// The highest op of this replica's log that agrees with `headers`, the
    /// last headers of another log, or `None` if this log cannot be checked
    /// against them. Ops up to commit_min are executed, so committed, and
    /// in every later view's log; above it, this log must chain to the
    /// first of `headers`.
    fn agree(&self, headers: &[Header]) -> Option<u64> {
        let Some(first) = headers.first() else {
            assert_eq!(
                self.commit_min,
                0,
                "an executed op is in every later log: replica {} ({:?} in view {}, log \
                 {}..={}, sync {}) got no headers; start_view {:?}, target {:?}",
                self.config.replica,
                self.status,
                self.view,
                self.log_start,
                self.op,
                self.sync.is_some(),
                self.start_view,
                self.target_key,
            );
            return Some(0);
        };
        let below = first.op.get() - 1;
        let mut agree = if self.op < below {
            if self.commit_min < self.op {
                return None;
            }
            self.op
        } else if self.commit_min >= below || self.checksum_at(below) == Some(first.parent.get()) {
            below
        } else {
            return None;
        };
        if agree == below {
            for h in headers {
                let op = h.op.get();
                // Before the checkpoint its log starts from, it holds no
                // header; the checkpoint's ops are in every later log.
                let covered = op < self.log_start;
                if op > self.op || !covered && self.checksum_at(op) != Some(h.checksum.get()) {
                    break;
                }
                agree = op;
            }
        }
        assert!(
            agree >= self.commit_min,
            "an executed op is in every later view's log: replica {} executed op {} (log \
             {}..={}), and its log agrees with the headers of ops {}..={} up to op {agree}",
            self.config.replica,
            self.commit_min,
            self.log_start,
            self.op,
            first.op.get(),
            headers.last().map_or(0, |h| h.op.get()),
        );
        Some(agree)
    }

    /// The view change waits for a prepare only repair (T2.2.4) can bring.
    fn blocked(&mut self) {
        if self.blocked_view != Some(self.view) {
            self.blocked_view = Some(self.view);
            self.repairs += 1;
        }
    }

    /// Whether the log can be cut after `op` now: no append past it is in
    /// flight, nor a read of an op past it.
    fn truncate_ready(&self, op: u64) -> bool {
        (op >= self.appended || self.durable == self.appended) && !self.wal.reading_after(op)
    }

    /// Drops every op of the log after `op`, from memory and the WAL.
    fn truncate(&mut self, op: u64) {
        assert!(op >= self.commit_min, "an executed op is never truncated");
        assert!(self.truncate_ready(op));
        if op >= self.op {
            return;
        }
        for k in op + 1..=self.op {
            let checksum = self.checksum_at(k).expect("held");
            self.record_truncated(k, checksum);
            self.set_faulty(k, false);
        }
        let parent = self.checksum_at(op).expect("held");
        while self.pipeline.back().is_some_and(|e| e.op > op) {
            self.pipeline.pop_back();
        }
        if op < self.appended {
            self.wal.truncate(op, parent);
            self.appended = op;
        }
        self.op = op;
        self.parent = parent;
        self.durable = self.durable.min(op);
        self.acknowledged = self.acknowledged.min(op);
        self.written = self.written.min(op);
        self.loaded = None;
    }

    fn record_truncated(&mut self, op: u64, checksum: u128) {
        if self.truncated.len() == TRUNCATED_KEPT {
            self.truncated.pop_front();
        }
        self.truncated.push_back((op, checksum, self.view));
        self.truncations += 1;
    }

    /// A start_view of a later view, or of this view while its change is
    /// in progress, from that view's primary: adopted once this replica's
    /// view and the WAL allow (`ReceiveStartView` in the model). One of its
    /// view in status normal, asked for by a backup whose log fell behind,
    /// gives it the primary's last headers.
    fn on_start_view<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let view = header.view.get();
        let primary = self.primary_of(view);
        if view < self.view || header.replica != primary || primary == self.config.replica {
            if self.status == Status::RecoveringHead && view < self.view {
                // The group runs a view below this replica's durable one,
                // whose start_view alone fixes its head: a vote for the view
                // after its own makes the others join its view (section 4).
                // The vote carries nothing of its log.
                let mut header = self.header(Command::StartViewChange);
                header.view = (self.view + 1).into();
                if let Some(message) = self.message(&mut header) {
                    self.broadcast(io, &message);
                }
            }
            return;
        }
        let (op, commit) = (header.op.get(), header.commit.get());
        let valid = sent(op, body).is_some_and(|ops| parse_headers(body, ops, &mut self.scratch));
        if commit > op || !valid {
            self.dropped[Dropped::Invalid as usize] += 1;
            return;
        }
        self.lags(op);
        if op < self.commit_min {
            // Sent before this replica loaded a later checkpoint by state
            // sync: the primary's log has gone past it since.
            return;
        }
        if self.status == Status::RecoveringHead {
            if view == self.log_view && header.timestamp.get() != self.nonce {
                // Not the answer to a request sent since the restart: it may
                // have waited in the primary's queue since before ops this
                // replica acknowledged in the view, which ring replication
                // brought it from another replica.
                return;
            }
            // A start_view of its view or a later one, from a primary in
            // status normal, fixes an uncertain head: adopted once checked.
            self.target.clear();
            self.target.extend_from_slice(&self.scratch);
            self.target_from = primary;
            self.start_view = Some((view, commit));
            self.progress();
            return self.advance(io);
        }
        if view == self.view && self.status == Status::Normal {
            self.stale = false;
            self.progress();
            if op > self.log_op() {
                self.extend_log();
            }
            self.commit_max = self.commit_max.max(commit);
            return self.execute(io);
        }
        if view == self.view && self.log_view == view {
            return;
        }
        if view > self.view {
            self.join(io, view);
        }
        self.target.clear();
        self.target.extend_from_slice(&self.scratch);
        self.target_from = primary;
        self.start_view = Some((view, commit));
        self.advance(io);
    }

    /// In status normal: the primary's last headers, in `scratch`, go past
    /// the log's. They follow on from the log's headers, or they replace
    /// them and repair brings the headers between.
    fn extend_log(&mut self) {
        let first = self.scratch[0].op.get();
        let parent = self.scratch[0].parent.get();
        if first <= self.log_op() + 1 && self.log_checksum(first - 1) == Some(parent) {
            while self.log_headers.back().is_some_and(|h| h.op.get() >= first) {
                self.log_headers.pop_back();
            }
        } else {
            self.log_headers.clear();
        }
        let held = self.op;
        let room = LOG_HEADERS_MAX - self.log_headers.len();
        let new = self.scratch.iter().filter(|h| h.op.get() > held);
        self.log_headers.extend(new.take(room));
    }

    /// Adopts the start_view held: keeps the ops of the log that agree with
    /// its headers and truncates the rest, then makes the view, log_view
    /// and headers durable. A log that cannot be checked against them waits
    /// for repair to bring the headers before them.
    fn adopt<I: Io>(&mut self, io: &mut I) {
        let Some((view, commit)) = self.start_view else {
            return;
        };
        // A replica with an uncertain head adopts a start_view of its own
        // log_view too: its log is checked against the headers either way.
        let head = self.status == Status::RecoveringHead;
        if view < self.view || !head && (view != self.view || self.log_view == view) {
            self.start_view = None;
            return;
        }
        let Some(agree) = self.agree(&self.target) else {
            return self.blocked();
        };
        if !self.truncate_ready(agree) {
            return; // The WAL finishes its appends first.
        }
        if head {
            // Its WAL's ops past the agreed log stay as copies to serve.
            self.wal
                .rewind(agree, self.checksum_at(agree).expect("held"));
            self.appended = self.appended.min(agree);
        }
        self.truncate(agree);
        self.log_headers.clear();
        let held = self.op;
        let new = self.target.iter().filter(|h| h.op.get() > held);
        self.log_headers.extend(new);
        if head {
            // Its head is the start_view's now: it takes part in the view.
            self.status = Status::ViewChange;
            self.view = view;
            self.vote_view = self.vote_view.max(view);
            self.votes = 0;
            self.arm(io.monotonic());
        }
        self.log_view = view;
        self.commit_max = self.commit_max.max(commit);
        self.start_view = None;
        self.persist(io);
    }

    /// The installed log is durable: the view starts (`StartView` in the
    /// model). The primary sends start_view and commits the kept suffix from
    /// this view's prepare_oks; a backup acknowledges every durable
    /// uncommitted op it holds.
    fn start<I: Io>(&mut self, io: &mut I) {
        self.status = Status::Normal;
        self.arm(io.monotonic());
        // Push the view hint to every client that sent this replica a
        // request, so that none waits for its retry to find the primary.
        for i in 0..self.inbound.len() {
            if self.inbound[i].client {
                self.hint(io, self.inbound[i].connection);
            }
        }
        if self.is_primary() {
            self.view_commit = self.commit_max;
            let (me, durable) = (1 << self.config.replica, self.durable);
            for entry in &mut self.pipeline {
                entry.acks = if entry.op <= durable { me } else { 0 };
            }
            self.send_start_view(io, None);
            self.commit(io);
        } else {
            for op in self.commit_max + 1..=self.durable {
                self.acknowledge(io, op);
            }
            self.execute(io);
        }
    }

    /// Sends start_view, with the headers of the last ops of the log, to
    /// the replica that sent `request`, with its nonce, or to every other
    /// replica.
    fn send_start_view<I: Io>(&mut self, io: &mut I, request: Option<&Header>) {
        let mut header = self.header(Command::StartView);
        header.op = self.op.into();
        header.commit = self.commit_max.into();
        header.timestamp = request.map_or(0.into(), |r| r.timestamp);
        let Some(message) = self.headers_message(&mut header, &[], self.window(self.op)) else {
            return; // A backup that misses it asks again.
        };
        match request {
            Some(r) => self.send(io, r.replica, &message),
            None => self.broadcast(io, &message),
        }
    }

    /// Answers request_headers for ops `first` (the body, a little-endian
    /// u64) to `op` of the log: the headers it holds, consecutive and
    /// ending at `op`, at most [`VIEW_HEADERS`]; "not available" if `op` is
    /// outside the WAL. Before the checkpoint its log starts from, the
    /// headers its WAL still holds that chain back from that checkpoint's
    /// header: a peer short of the checkpoint repairs from them, and from
    /// the prepares served by checksum ([`Self::on_request_prepare`]).
    fn on_request_headers<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let Ok(bytes) = <[u8; 8]>::try_from(body) else {
            return; // Not a request this replica answers.
        };
        let (to, last, first) = (header.replica, header.op.get(), u64::from_le_bytes(bytes));
        if to == self.config.replica || last == 0 || first > last || !self.view_durable() {
            return;
        }
        let low = first
            .max(last.saturating_sub(VIEW_HEADERS as u64 - 1))
            .max(1);
        if last < self.log_start {
            let from = self.chained_before_log(low);
            if from > last {
                return self.not_available(io, to, last);
            }
            let mut reply = self.header(Command::Headers);
            reply.op = last.into();
            if let Some(message) = self.headers_message(&mut reply, &[], from..=last) {
                self.send(io, to, &message);
            }
            return;
        }
        if last < self.wal_first() {
            return self.not_available(io, to, last);
        }
        let mut from = last + 1;
        while from > low && self.log_header(from - 1).is_some() {
            from -= 1;
        }
        if from > last {
            return; // Nothing held: another peer answers.
        }
        let mut reply = self.header(Command::Headers);
        reply.op = last.into();
        if let Some(message) = self.headers_message(&mut reply, &[], from..=last) {
            self.send(io, to, &message);
        }
    }

    /// The first op, down to `low`, from which the WAL's header ring holds
    /// every header before the checkpoint the log starts from, each the
    /// parent of the next and the last the parent of the checkpoint's: the
    /// log start if none.
    fn chained_before_log(&self, low: u64) -> u64 {
        let mut parent = self.log_header(self.log_start).map(|h| h.parent.get());
        let mut from = self.log_start;
        while from > low {
            let Some(h) =
                (self.wal.header_of(from - 1)).filter(|h| Some(h.checksum.get()) == parent)
            else {
                break;
            };
            parent = Some(h.parent.get());
            from -= 1;
        }
        from
    }

    /// Tells replica `to` that op `op` is outside this replica's WAL: a
    /// headers message with none.
    fn not_available<I: Io>(&mut self, io: &mut I, to: u8, op: u64) {
        let mut reply = self.header(Command::Headers);
        reply.op = op.into();
        if let Some(message) = self.message(&mut reply) {
            self.send(io, to, &message);
        }
    }

    /// Headers that repair asked for: taken if they end just before the
    /// first header of the log repaired toward and chain to it, so that the
    /// chain vouches for them whoever sent them.
    fn on_headers(&mut self, header: &Header, body: &[u8]) {
        let last = header.op.get();
        if body.is_empty() {
            // Not available there: ask another peer. When none has it, the
            // replica lags further than every WAL reaches.
            self.unavailable += 1;
            self.repair_attempt = self.repair_attempt.wrapping_add(1);
            self.unavailable_peers |= 1 << header.replica;
            let all = u64::MAX >> (64 - u32::from(self.replica_count()));
            let others = all & !(1 << self.config.replica);
            if self.unavailable_peers & others == others {
                self.start_sync();
            }
            return self.progress();
        }
        let count = (body.len() / HEADER) as u64;
        if last < count || count > VIEW_HEADERS as u64 {
            self.dropped[Dropped::Invalid as usize] += 1;
            return;
        }
        if !parse_headers(body, last + 1 - count..=last, &mut self.scratch) {
            self.dropped[Dropped::Invalid as usize] += 1;
            return;
        }
        let parent = self.scratch.last().expect("not empty").checksum.get();
        let checking = self.status == Status::ViewChange && self.log_view < self.view
            || self.status == Status::RecoveringHead && self.start_view.is_some();
        let (low, front) = if checking {
            (self.commit_min + 1, self.target.first())
        } else if self.status == Status::Normal {
            (self.op + 1, self.log_headers.front())
        } else {
            return;
        };
        let Some(front) = front.copied() else { return };
        if front.op.get() != last + 1 || front.parent.get() != parent {
            return; // Not the headers asked for.
        }
        // A late answer may hold ops this replica has since taken.
        let low = low.clamp(last + 1 - count, last + 1);
        let new = &self.scratch[(low - (last + 1 - count)) as usize..];
        if self.status == Status::Normal {
            if self.log_headers.len() + new.len() > LOG_HEADERS_MAX {
                return;
            }
            for h in new.iter().rev() {
                self.log_headers.push_front(*h);
            }
        } else {
            if self.target.len() + new.len() > LOG_HEADERS_MAX {
                return;
            }
            self.target.splice(0..0, new.iter().copied());
        }
        self.unavailable_peers = 0;
        self.progress();
    }

    /// Answers request_prepare for op `op` with the checksum in the body: the
    /// prepare, from memory or read from the WAL; "not available" if `op` is
    /// outside the WAL; nack_prepare from a replica in the view change of
    /// the asking new primary that certainly never acknowledged it; else
    /// nothing. A slot a read found damaged answers nothing.
    fn on_request_prepare<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let (to, op) = (header.replica, header.op.get());
        let Ok(bytes) = <[u8; CHECKSUM]>::try_from(body) else {
            return; // Not a request this replica sent or answers.
        };
        let checksum = u128::from_le_bytes(bytes);
        if to == self.config.replica || op == 0 || !self.view_durable() {
            return;
        }
        // Up to the checkpoint its log starts from, its WAL may still hold
        // the prepares of the log before, which a peer that has not reached
        // that checkpoint needs: served by checksum, as the WAL holds them.
        let before = op <= self.log_start;
        let old = before
            && self
                .wal
                .header_of(op)
                .is_some_and(|h| h.checksum.get() == checksum);
        if before && !old || !before && op < self.wal_first() {
            return self.not_available(io, to, op);
        }
        if self.is_faulty(op) {
            return; // A damaged slot neither answers nor nacks.
        }
        let held = old || op <= self.op && self.checksum_at(op) == Some(checksum);
        if self.kept(op, checksum) || held {
            // Up to a pipeline of reads per peer, as many as a backup
            // catching up asks for, and none while a sync waits for the
            // WAL to be idle; it asks again.
            let syncing = matches!(self.sync, Some(Sync::Asking | Sync::Adopting(_)));
            let serving = &self.serving[usize::from(to)];
            if serving.len() == PIPELINE || serving.iter().any(|&(o, _)| o == op) {
                return;
            }
            if let Some(i) = self.index(op) {
                let message = self.pipeline[i].message.clone();
                self.serving[usize::from(to)].push_back((op, Some(message)));
                return self.answer(io, to);
            }
            if !syncing
                && let Some(buffer) = self.pool.acquire()
                && self.wal.read(io, op, buffer).is_ok()
            {
                self.serving[usize::from(to)].push_back((op, None));
            }
            return;
        }
        let asking = self.status == Status::ViewChange
            && header.view.get() == self.view
            && to == self.primary()
            && self.log_view < self.view;
        // Unless it holds another prepare there, an op it may have written
        // before a restart is never nacked.
        let written = op <= self.written && self.checksum_at(op).is_none();
        if asking && !written {
            self.send_nack(io, to, op, checksum);
        }
    }

    /// Whether the WAL keeps op `op`, past the log, with checksum
    /// `checksum`: a copy from before a restart with an uncertain head.
    fn kept(&self, op: u64, checksum: u128) -> bool {
        op > self.op
            && self
                .wal
                .header_of(op)
                .is_some_and(|h| h.checksum.get() == checksum)
    }

    /// Sends nack_prepare for op `op` with checksum `checksum`: this replica
    /// certainly never acknowledged it, as it never wrote that prepare at
    /// that op in its log (document 02 section 2).
    fn send_nack<I: Io>(&mut self, io: &mut I, to: u8, op: u64, checksum: u128) {
        assert!(!self.is_faulty(op), "a damaged slot is never nacked");
        assert!(
            op > self.op || self.checksum_at(op).is_some_and(|c| c != checksum),
            "a nack never names a prepare this replica holds or may hold"
        );
        self.nacks_sent += 1;
        let mut nack = self.header(Command::NackPrepare);
        nack.op = op.into();
        if let Some(message) = self.message_with(&mut nack, &checksum.to_le_bytes()) {
            self.send(io, to, &message);
        }
    }

    /// At a new primary: a nack for the op it repairs.
    fn on_nack_prepare<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let Ok(bytes) = <[u8; CHECKSUM]>::try_from(body) else {
            return; // Not a request this replica sent or answers.
        };
        let (op, checksum) = (header.op.get(), u128::from_le_bytes(bytes));
        let wanted = self.installing()
            && header.view.get() == self.view
            && op == self.op + 1
            && self
                .target_header(op)
                .is_some_and(|h| h.checksum.get() == checksum);
        if !wanted {
            return;
        }
        if (self.nack.0, self.nack.1) != (op, checksum) {
            self.nack = (op, checksum, 0);
        }
        self.nack.2 |= 1 << header.replica;
        self.advance(io);
    }

    /// A read of op `op` from the WAL finished: its prepare goes to each
    /// peer that asked for it; a damaged slot is marked faulty, to be
    /// written again from a peer's copy.
    fn on_read<I: Io>(&mut self, io: &mut I, op: u64, result: Result<Message, ReadError>) {
        match result {
            Ok(message) => {
                for to in 0..self.replica_count() {
                    let serving = &self.serving[usize::from(to)];
                    let Some(i) = serving.iter().position(|(o, m)| *o == op && m.is_none()) else {
                        continue;
                    };
                    if to != self.config.replica {
                        self.serving[usize::from(to)][i].1 = Some(message.clone());
                        self.answer(io, to);
                    } else {
                        self.serving[usize::from(to)].remove(i);
                        if op > self.op {
                            // A kept copy: taken as a peer's answer is.
                            let size = Header::decode(message.bytes()).expect("read whole").size;
                            self.receive(io, &message.bytes()[..size.get() as usize]);
                        } else {
                            self.loaded = Some((op, message.clone()));
                        }
                    }
                }
                // Read whole after all: the fault was in the read, and
                // repair goes on to the next op now.
                if self.is_faulty(op) {
                    self.set_faulty(op, false);
                    self.progress();
                }
                // Replay, or a new primary filling its pipeline, goes on.
                self.execute(io);
                self.advance(io);
            }
            Err(_) => {
                for serving in &mut self.serving {
                    serving.retain(|(o, m)| *o != op || m.is_some());
                }
                for to in 0..self.replica_count() {
                    if to != self.config.replica {
                        self.answer(io, to);
                    }
                }
                if (self.wal_first()..=self.op).contains(&op) && op <= self.appended {
                    self.set_faulty(op, true);
                }
            }
        }
    }

    /// Reads the faulty slot of op `op` again, or the copy of it the WAL
    /// kept, unless a read for this replica is in flight: a misdirected or
    /// failed read marks a slot faulty that holds its prepare whole.
    fn read_again<I: Io>(&mut self, io: &mut I, op: u64) {
        let me = usize::from(self.config.replica);
        if self.serving[me].is_empty()
            && let Some(buffer) = self.pool.acquire()
            && self.wal.read(io, op, buffer).is_ok()
        {
            self.serving[me].push_back((op, None));
        }
    }

    /// Sends peer `to` the prepares it asked for that are read, in the
    /// order it asked, up to the first still being read.
    fn answer<I: Io>(&mut self, io: &mut I, to: u8) {
        while let Some((_, Some(_))) = self.serving[usize::from(to)].front() {
            let (_, message) = self.serving[usize::from(to)].pop_front().expect("front");
            self.send(io, to, &message.expect("read"));
        }
    }

    /// What repair asks a peer for next, if anything: the headers that let
    /// this replica check its log against the one it installs or adopts,
    /// or that link its prepares to its log's last headers; the next
    /// prepare those headers name; or a copy of a prepare whose slot is
    /// damaged.
    fn need(&self) -> Option<Need> {
        match self.sync {
            Some(Sync::Asking) => return Some(Need::SyncCheckpoint),
            Some(Sync::Adopting(_)) => return None,
            Some(Sync::Fetching) | None => {}
        }
        let installing = self.installing();
        let head = self.status == Status::RecoveringHead;
        if head && self.start_view.is_none() {
            // Asks each replica in turn; a primary in status normal answers.
            return Some(Need::StartView);
        }
        // A damaged op that replay, or a new primary's fill, reads next
        // comes first: neither moves on until it is repaired. Not in
        // recovering_head, which takes no prepare until its head is fixed.
        let replay = (self.commit_min < self.commit_max).then_some(self.commit_min + 1);
        let fill = (installing && !self.filled())
            .then(|| self.pipeline.front().map_or(self.op, |e| e.op - 1));
        let next = [replay, fill].into_iter().flatten().filter(|_| !head);
        if let Some(op) = next
            .into_iter()
            .find(|&op| op <= self.op && self.is_faulty(op))
        {
            let checksum = self.checksum_at(op)?;
            return Some(Need::Prepare { op, checksum });
        }
        let adopting = (self.status == Status::ViewChange || head) && self.start_view.is_some();
        if installing || adopting {
            let first = self.target.first()?.op.get();
            let end = self.target.last()?.op.get();
            let Some(agree) = self.agree(&self.target) else {
                return Some(Need::Headers {
                    first: self.commit_min + 1,
                    last: first - 1,
                });
            };
            if agree + 1 < first {
                return Some(Need::Headers {
                    first: agree + 1,
                    last: first - 1,
                });
            }
            let room = self.pipeline.len() < PIPELINE && self.room(agree + 1);
            if installing && agree == self.op && agree < end && room {
                let checksum = self.target_header(agree + 1)?.checksum.get();
                return Some(Need::Prepare {
                    op: agree + 1,
                    checksum,
                });
            }
        } else if self.status == Status::Normal && !self.is_primary() {
            if self.stale {
                return Some(Need::StartView);
            }
            if let Some(front) = self.log_headers.front()
                && front.op.get() > self.op + 1
            {
                return Some(Need::Headers {
                    first: self.op + 1,
                    last: front.op.get() - 1,
                });
            }
            if let Some(need) = self.catch_up(self.op) {
                return Some(need);
            }
        }
        if self.faulty_count == 0 {
            return None;
        }
        let op = (self.wal_first()..=self.op).find(|&op| self.is_faulty(op))?;
        Some(Need::Prepare {
            op,
            checksum: self.checksum_at(op)?,
        })
    }

    /// The prepare after op `after` that a backup in status normal asks
    /// for, if its headers go past its log's end and its pipeline has room
    /// for it and for every prepare asked for before it.
    fn catch_up(&self, after: u64) -> Option<Need> {
        let op = after + 1;
        let free = (PIPELINE - self.pipeline.len()) as u64;
        if op > self.log_op() || op > self.op + free || !self.room(op) {
            return None;
        }
        let checksum = self.log_checksum(op)?;
        Some(Need::Prepare { op, checksum })
    }

    /// The repair task (`Class::Repair`): sends the request repair needs
    /// next. One request is in flight at a time, which bounds what repair
    /// costs the commit path, except while a backup in status normal
    /// catches up with its primary's log: one prepare at a time is slower
    /// than a primary prepares under load, so it keeps a request in flight
    /// for each free slot of its pipeline, up to [`PIPELINE`]. Returns
    /// whether it sent one.
    fn repair<I: Io>(&mut self, io: &mut I) -> bool {
        let need = if !self.repair_sent {
            self.need()
        } else if self.status == Status::Normal
            && !self.is_primary()
            && self.asked > self.op
            && self
                .need()
                .is_some_and(|n| Some(n) == self.catch_up(self.op))
        {
            match self.catch_up(self.asked) {
                Some(need) => Some(need),
                None => return false,
            }
        } else {
            return false;
        };
        let Some(need) = need else {
            self.repair.stop();
            return false;
        };
        let n = u32::from(self.replica_count());
        if n == 1 {
            return false;
        }
        // The replica that sent the headers repaired toward, or the
        // primary, first; then each other one in turn.
        let me = u32::from(self.config.replica);
        let start = if self.installing() || self.start_view.is_some() {
            u32::from(self.target_from)
        } else {
            u32::from(self.primary())
        };
        let mut to = (start + self.repair_attempt % n) % n;
        if to == me {
            to = (to + 1) % n;
        }
        let to = u8::try_from(to).expect("a replica index");
        let mut header;
        let message = match need {
            Need::SyncCheckpoint => {
                header = self.header(Command::RequestSyncCheckpoint);
                self.message(&mut header)
            }
            Need::StartView => {
                header = self.header(Command::RequestStartView);
                assert!(
                    self.status != Status::RecoveringHead || self.nonce > 0,
                    "a restart with an uncertain head sets a nonce"
                );
                header.timestamp = self.nonce.into();
                self.message(&mut header)
            }
            Need::Headers { first, last } => {
                header = self.header(Command::RequestHeaders);
                header.op = last.into();
                self.message_with(&mut header, &first.to_le_bytes())
            }
            Need::Prepare { op, checksum } => {
                // A damaged slot is read again on the first ask, and a copy
                // the WAL kept on each: whichever comes first repairs. Only
                // once for a damaged slot, as a read in flight makes the WAL
                // refuse to write the peer's copy back.
                let first = self.asked != op;
                self.asked = op;
                if first && self.is_faulty(op) || self.kept(op, checksum) {
                    self.read_again(io, op);
                }
                header = self.header(Command::RequestPrepare);
                header.op = op.into();
                self.message_with(&mut header, &checksum.to_le_bytes())
            }
        };
        let Some(message) = message else {
            return false;
        };
        if !self.view_durable() {
            return false; // Early in a view change; the next try sends it.
        }
        // A sync asks every peer at once: a quorum of them must name the
        // same checkpoint.
        match need {
            Need::SyncCheckpoint => self.broadcast(io, &message),
            _ => self.send(io, to, &message),
        }
        self.repair_sent = true;
        if self.repair.deadline().is_none() {
            self.repair.start(io.monotonic());
        }
        true
    }

    /// Whether the view is durable, so that messages of it may be sent.
    fn view_durable(&self) -> bool {
        self.superblock.record().expect("formatted").vsr.view == self.view
    }

    /// A header of `command` from this replica in its view.
    fn header(&self, command: Command) -> Header {
        let mut header = Header::new_zeroed();
        header.cluster = self.config.cluster.into();
        header.group = self.config.group.into();
        header.view = self.view.into();
        header.replica = self.config.replica;
        header.command = command as u8;
        header.operation = Operation::None as u8;
        header.version = VERSION;
        header
    }

    /// Seals `header` with an empty body into a buffer, if one is free;
    /// without one the message is not sent, as the protocol resends.
    fn message(&self, header: &mut Header) -> Option<Message> {
        header.seal(&[]);
        let mut message = self.pool.acquire()?;
        message.bytes_mut().expect("only handle")[..HEADER].copy_from_slice(header.as_bytes());
        Some(message)
    }

    /// Seals `header` with `body` into a buffer, if one is free.
    fn message_with(&self, header: &mut Header, body: &[u8]) -> Option<Message> {
        let mut message = self.pool.acquire()?;
        let bytes = message.bytes_mut().expect("only handle");
        bytes[HEADER..HEADER + body.len()].copy_from_slice(body);
        header.seal(&bytes[HEADER..HEADER + body.len()]);
        bytes[..HEADER].copy_from_slice(header.as_bytes());
        Some(message)
    }

    /// Sends `message` to every other replica.
    fn broadcast<I: Io>(&mut self, io: &mut I, message: &Message) {
        for r in 0..self.replica_count() {
            if r != self.config.replica {
                self.send(io, r, message);
            }
        }
    }

    /// Sends the sealed message in `message` to replica `to`, after those
    /// queued before it. Without a connection open or being opened, or with
    /// a full queue, it is dropped, as the protocol resends.
    fn send<I: Io>(&mut self, io: &mut I, to: u8, message: &Message) {
        let header = Header::decode(message.bytes()).expect("sealed");
        let command = header.command().expect("sealed");
        // A replica with an uncertain head never sends its log to a view
        // change, nor nacks, nor acknowledges (document 02 section 5).
        assert!(
            self.status != Status::RecoveringHead
                || !matches!(
                    command,
                    Command::DoViewChange | Command::PrepareOk | Command::NackPrepare
                ),
            "a replica in recovering_head sends {command:?}"
        );
        self.sent[command as usize] += 1;
        // A vote changes nothing at its sender; every other message stands
        // on the sender's view, and in status normal on its log_view, which
        // must be durable first (document 02 section 4).
        if header.command() != Some(Command::StartViewChange) {
            let durable = &self.superblock.record().expect("formatted").vsr;
            let view = header.view.get();
            assert!(
                view <= durable.view,
                "a message of view {view} is sent before the view is durable"
            );
            self.sent_view = self.sent_view.max(view);
            if self.status == Status::Normal {
                assert_eq!(
                    durable.log_view, self.view,
                    "a message is sent in status normal before its log_view is durable"
                );
                self.sent_log_view = self.sent_log_view.max(self.view);
            }
        }
        let link = &mut self.links[usize::from(to)];
        if (link.connection.is_some() || link.connecting) && link.queue.len() < OUTBOX {
            link.queue.push_back(message.clone());
            self.flush(io, to);
        }
    }

    /// Sends what is queued for replica `to`, in order, as far as the
    /// connection, the bound on sends in flight and the backend allow.
    fn flush<I: Io>(&mut self, io: &mut I, to: u8) {
        let link = &mut self.links[usize::from(to)];
        let Some(connection) = link.connection else {
            return;
        };
        while link.sending < OUTBOX as u32
            && let Some(message) = link.queue.pop_front()
        {
            let len = Header::decode(message.bytes()).expect("sealed").size.get();
            if let Err(Full(message)) =
                io.send(tag(T_SEND, u64::from(to)), connection, len, message)
            {
                link.queue.push_front(message);
                return; // Retried on the next completion or tick.
            }
            link.sending += 1;
        }
    }

    /// Opens missing connections, accepts, and posts receives that a full
    /// pool or backend refused before.
    fn connect<I: Io>(&mut self, io: &mut I) {
        for r in 0..self.replica_count() {
            let link = &mut self.links[usize::from(r)];
            if r == self.config.replica || link.connection.is_some() || link.connecting {
                continue;
            }
            let peer = self.config.peers[usize::from(r)];
            link.connecting = io.connect(tag(T_CONNECT, u64::from(r)), peer).is_ok();
        }
        if !self.accepting {
            self.accepting = io.accept(tag(T_ACCEPT, 0)).is_ok();
        }
        for i in 0..self.inbound.len() {
            if !self.inbound[i].posted
                && let Some(buffer) = self.pool.acquire()
            {
                self.post(io, i, buffer);
            }
        }
    }

    fn post<I: Io>(&mut self, io: &mut I, i: usize, buffer: Message) {
        let connection = self.inbound[i].connection;
        let tag = tag(T_RECV, connection.0);
        self.inbound[i].posted = io.recv(tag, connection, buffer).is_ok();
    }
}

/// The ops of the last [`VIEW_HEADERS`] headers of a log whose head is
/// `op`.
fn window(op: u64) -> std::ops::RangeInclusive<u64> {
    op.saturating_sub(VIEW_HEADERS as u64 - 1).max(1)..=op
}

/// The ops of the headers in `body`, a do_view_change's or start_view's,
/// whose log's head is `op`: the last [`VIEW_HEADERS`] of the log, or fewer
/// when the sender's log starts at a checkpoint after the first of them.
/// `None` when the body cannot be that.
fn sent(op: u64, body: &[u8]) -> Option<RangeInclusive<u64>> {
    let count = (body.len() / HEADER) as u64;
    let whole = window(op).count() as u64;
    let start = (op + 1).checked_sub(count)?;
    let short = count < whole && !start.is_multiple_of(CHECKPOINT_INTERVAL);
    (count <= whole && (count > 0 || whole == 0) && !short).then_some(start..=op)
}

/// Reads into `into` the headers of a do_view_change, start_view or headers
/// body: the prepares of `ops`, each chained to the one before. Returns
/// whether the body is that.
fn parse_headers(bytes: &[u8], ops: RangeInclusive<u64>, into: &mut Vec<Header>) -> bool {
    into.clear();
    if bytes.len() != HEADER * ops.clone().count() {
        return false;
    }
    for (k, chunk) in ops.zip(bytes.chunks_exact(HEADER)) {
        let Ok(&header) = Header::decode(chunk) else {
            return false;
        };
        let chained = into
            .last()
            .is_none_or(|p| header.parent.get() == p.checksum.get());
        if header.command() != Some(Command::Prepare) || header.op.get() != k || !chained {
            return false;
        }
        into.push(header);
    }
    true
}

impl<I: Io, S: StateMachine> Tasks<I> for Replica<'_, S> {
    fn complete(&mut self, io: &mut I, completion: Completion) {
        if self.opening.is_some() {
            return self.open_step(io, Some(completion));
        }
        match completion {
            Completion::Connected { tag, result } => {
                let to = u8::try_from(tag & 0xff).expect("an index");
                let link = &mut self.links[usize::from(to)];
                link.connecting = false;
                link.connection = result.ok();
                if link.connection.is_none() {
                    link.queue.clear();
                }
                self.flush(io, to);
            }
            Completion::Accepted { result, .. } => {
                self.accepting = false;
                // A failed accept is retried on the next tick, not at once,
                // so a failing network cannot spin with the clock stopped.
                let Ok(connection) = result else { return };
                if self.inbound.len() == INBOUND_PER_REPLICA * self.config.peers.len() {
                    io.close(connection); // The peer reconnects later.
                } else {
                    self.inbound.push(Inbound {
                        connection,
                        posted: false,
                        sending: false,
                        client: false,
                    });
                }
                self.connect(io);
            }
            Completion::Received {
                tag,
                buffer,
                result,
            } => {
                let connection = Connection(tag & ((1 << 48) - 1));
                let Some(i) = self.inbound.iter().position(|c| c.connection == connection) else {
                    return; // Closed already.
                };
                let Ok(len) = result else {
                    self.inbound.swap_remove(i);
                    io.close(connection);
                    return;
                };
                self.inbound[i].posted = false;
                self.receive_on(io, &buffer.bytes()[..len as usize], Some(connection));
                self.post(io, i, buffer);
            }
            Completion::Sent { tag, .. } if tag >> 48 == T_REPLY => {
                let connection = Connection(tag & ((1 << 48) - 1));
                if let Some(c) = self.inbound.iter_mut().find(|c| c.connection == connection) {
                    c.sending = false;
                }
            }
            Completion::Sent { tag, result, .. } => {
                let to = u8::try_from(tag & 0xff).expect("an index");
                let link = &mut self.links[usize::from(to)];
                link.sending -= 1;
                if result.is_err() {
                    link.queue.clear();
                    if let Some(connection) = link.connection.take() {
                        io.close(connection); // The next tick reconnects.
                    }
                }
                self.flush(io, to);
            }
            Completion::Read { tag, .. }
            | Completion::Write { tag, .. }
            | Completion::Fsync { tag, .. }
                if tag >> 48 == T_SUPERBLOCK =>
            {
                if self.superblock.complete(io, completion).is_some() {
                    self.persisting = false;
                    self.checkpoint_durable(io);
                    self.take_checkpoint(io);
                    self.adopt_checkpoint(io);
                    self.advance(io);
                }
                self.wal.pump(io);
            }
            Completion::Read { tag, .. } | Completion::Write { tag, .. } if self.grid.owns(tag) => {
                self.on_grid(io, completion);
            }
            Completion::Read { .. } | Completion::Write { .. } | Completion::Fsync { .. } => {
                let (mut last, mut read, mut rewritten) = (None, None, None);
                self.wal.complete(io, completion, |event| match event {
                    Event::Appended { op } => last = Some(op),
                    Event::Read { op, result } => read = Some((op, result)),
                    Event::Rewritten { op } => rewritten = Some(op),
                });
                if let Some((op, result)) = read {
                    self.on_read(io, op, result);
                }
                if let Some(op) = rewritten
                    && self.is_faulty(op)
                {
                    self.set_faulty(op, false);
                    self.repaired += 1;
                    self.progress(); // The next damaged op goes out now.
                }
                if let Some(op) = last {
                    self.on_durable(io, op);
                    // A truncation may have waited for the WAL.
                    self.advance(io);
                }
                self.append(io);
                self.superblock.resume(io);
            }
            Completion::Grown { .. } => unreachable!("the replica does not grow the grid yet"),
        }
    }

    fn tick(&mut self, io: &mut I) {
        if self.opening.is_some() {
            return self.open_step(io, None);
        }
        self.connect(io);
        for r in 0..self.replica_count() {
            self.flush(io, r);
        }
        // Retry what a full backend or pool refused.
        self.wal.pump(io);
        self.superblock.resume(io);
        self.append(io);
        self.take_checkpoint(io);
        self.adopt_checkpoint(io);
        self.execute(io);
        self.advance(io);
        self.fall_back(io);
        let now = io.monotonic();
        if self.heartbeat.fire(now) {
            if self.is_primary() {
                self.on_heartbeat(io, now);
            } else {
                // In a view change: do_view_change again, as it may be lost.
                self.send_do_view_change(io);
                self.heartbeat.start(now);
            }
        }
        if self.suspicion.fire(now) {
            self.on_suspicion(io);
        }
        if self.ping.fire(now) {
            self.send_ping(io);
        }
        if self.repair.fire(now) {
            // No answer: ask the next peer.
            self.repair_sent = false;
            self.repair_attempt = self.repair_attempt.wrapping_add(1);
        }
        self.grid_tick(io);
    }

    fn run(&mut self, io: &mut I, class: Class) -> bool {
        self.opening.is_none()
            && class == Class::Repair
            && (self.repair(io) || self.grid_repair(io))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use granite_base::checksum::checksum;
    use granite_io::Network;
    use granite_io::memory::{Hub, Memory};
    use std::mem::offset_of;
    use zerocopy::TryFromBytes;

    const CLUSTER: u128 = 7;
    const GROUP: u32 = 3;
    const ALL: [Status; 4] = [
        Status::Normal,
        Status::ViewChange,
        Status::Recovering,
        Status::RecoveringHead,
    ];

    struct Noop;

    impl StateMachine for Noop {
        fn execute(&mut self, _: u64, _: u64, _: Operation, _: &[u8], _: &mut [u8]) -> u32 {
            0
        }

        fn events(&self, _: Operation, _: &[u8]) -> u64 {
            1
        }
    }

    fn commands() -> impl Iterator<Item = Command> {
        (0..COMMANDS).filter_map(|c| Command::try_read_from_bytes(&[c as u8]).ok())
    }

    /// A sealed message of `command` from replica 1, with no body.
    fn message(command: Command, cluster: u128, group: u32) -> Vec<u8> {
        let mut header = Header::new_zeroed();
        header.cluster = cluster.into();
        header.group = group.into();
        header.replica = 1;
        header.command = command as u8;
        header.version = VERSION;
        header.seal(&[]);
        header.as_bytes().to_vec()
    }

    /// The zones of a data file, with the grid cut to one sector.
    fn zones() -> [u64; 4] {
        let mut zones = granite_storage::layout::zone_sizes(FORMAT.grid_growth_step);
        zones[granite_io::Zone::Grid as usize] = FORMAT.sector_size;
        zones
    }

    /// Hands `r` every completion `io` has.
    fn drain(io: &mut Memory, r: &mut Replica<'_, Noop>) {
        while let Some(completion) = io.poll() {
            r.complete(io, completion);
        }
    }

    /// A sealed prepare of op `op` from replica 0 in view 0, chained to
    /// `parent`, with `body`.
    fn prepare(op: u64, parent: u128, body: &[u8]) -> Vec<u8> {
        let mut header = Header::new_zeroed();
        header.cluster = CLUSTER.into();
        header.group = GROUP.into();
        header.command = Command::Prepare as u8;
        header.version = VERSION;
        header.op = op.into();
        header.parent = parent.into();
        header.timestamp = op.into();
        header.seal(body);
        [header.as_bytes(), body].concat()
    }

    /// A sealed request with `body`.
    fn request(body: &[u8]) -> (Header, Vec<u8>) {
        let mut header = Header::new_zeroed();
        header.cluster = CLUSTER.into();
        header.group = GROUP.into();
        header.command = Command::Request as u8;
        header.version = VERSION;
        header.client = 9.into();
        header.seal(body);
        (header, body.to_vec())
    }

    #[test]
    fn with_a_full_pipeline_the_ninth_request_waits_and_a_full_queue_is_busy() {
        let (hub, pool) = (Hub::new(), MessagePool::new(24));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        // Backups 1 and 2 never answer, so nothing commits, but replica 1's
        // pong agrees with the primary's clock.
        let mut r = replica(&mut io, &pool);
        r.receive(&mut io, &message(Command::Pong, CLUSTER, GROUP));
        let (header, body) = request(b"x");
        for n in 1..=PIPELINE + REQUESTS_MAX {
            assert_eq!(r.request(&mut io, &header, &body), Ok(()));
            drain(&mut io, &mut r);
            assert_eq!(r.pipeline(), n.min(PIPELINE));
            assert_eq!(r.queued(), n.saturating_sub(PIPELINE));
        }
        assert_eq!((r.op(), r.durable(), r.commit_max()), (8, 8, 0));
        assert_eq!(r.request(&mut io, &header, &body), Err(Busy));
        assert_eq!((r.busy(), r.queued(), r.op()), (1, REQUESTS_MAX, 8));
        // An acknowledgement from backup 1 commits op 1, which makes room.
        let mut ok = Header::new_zeroed();
        ok.cluster = CLUSTER.into();
        ok.group = GROUP.into();
        ok.replica = 1;
        ok.command = Command::PrepareOk as u8;
        ok.version = VERSION;
        ok.op = 1.into();
        ok.seal(&[]);
        r.receive(&mut io, ok.as_bytes());
        drain(&mut io, &mut r);
        assert_eq!(
            (r.commit_min(), r.op(), r.pipeline(), r.queued()),
            (1, 9, 8, 7)
        );
        assert_eq!(r.replies(), 1);
    }

    /// The ring of each view starts at its primary and reaches every backup
    /// once, so a change of view recomputes it.
    #[test]
    fn the_ring_of_each_view_starts_at_its_primary_and_reaches_every_backup() {
        let (hub, pool) = (Hub::new(), MessagePool::new(8));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool);
        for (view, primary) in (0..6).zip([0, 1, 2, 0, 1, 2]) {
            r.view = view;
            let mut ring = vec![r.primary()];
            r.config.replica = r.primary();
            while let Some(next) = r.ring_next() {
                ring.push(next);
                r.config.replica = next;
            }
            assert_eq!(ring, [primary, (primary + 1) % 3, (primary + 2) % 3]);
        }
    }

    #[test]
    fn a_prepare_that_does_not_extend_the_chain_is_never_written() {
        let (hub, pool) = (Hub::new(), MessagePool::new(8));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let root = checksum(&CLUSTER.to_le_bytes());
        // Another parent, then a gap: neither submits a write.
        for bytes in [prepare(1, root ^ 1, b"a"), prepare(2, root, b"a")] {
            r.receive(&mut io, &bytes);
            assert_eq!(io.ready(), 0, "nothing was submitted");
        }
        assert_eq!((r.op(), r.gaps()), (0, 2));
        // The next op on the right parent is written, and acknowledged only
        // once the WAL reports it durable.
        r.receive(&mut io, &prepare(1, root, b"a"));
        assert!(io.ready() > 0, "the write was submitted");
        assert_eq!((r.op(), r.durable(), r.acknowledged()), (1, 0, 0));
        drain(&mut io, &mut r);
        assert_eq!((r.durable(), r.acknowledged()), (1, 1));
    }

    #[test]
    fn the_primary_replies_on_the_connection_the_request_came_on() {
        let (hub, pool) = (Hub::new(), MessagePool::new(8));
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: vec![Peer(0)],
        };
        // A group of one: its own durable write is a replication quorum.
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        let mut client = Memory::new(&hub, Peer(7), [0; 4], 8, 7);
        client.connect(1, Peer(0)).unwrap();
        let mut connection = None;
        let (header, body) = request(b"hello");
        let mut reply = None;
        for _ in 0..20 {
            drain(&mut io, &mut r);
            while let Some(completion) = client.poll() {
                match completion {
                    Completion::Connected { tag: 1, result } => {
                        let c = result.unwrap();
                        connection = Some(c);
                        let mut message = pool.acquire().unwrap();
                        let bytes = message.bytes_mut().unwrap();
                        bytes[..HEADER].copy_from_slice(header.as_bytes());
                        bytes[HEADER..HEADER + body.len()].copy_from_slice(&body);
                        client.send(2, c, header.size.get(), message).unwrap();
                        client.recv(3, c, pool.acquire().unwrap()).unwrap();
                    }
                    Completion::Received { buffer, result, .. } => {
                        reply = Some(
                            *Header::decode(&buffer.bytes()[..result.unwrap() as usize]).unwrap(),
                        );
                    }
                    _ => {}
                }
            }
        }
        assert!(connection.is_some());
        let reply = reply.expect("a reply");
        assert_eq!(reply.command(), Some(Command::Reply));
        assert_eq!((reply.op.get(), reply.client.get()), (1, 9));
        assert_eq!((r.commit_min(), r.replies()), (1, 1));
    }

    /// Runs `r` and `client` for a while. The client keeps a receive posted
    /// on its connection, which it notes once connected, and collects the
    /// headers it receives.
    fn exchange(
        io: &mut Memory,
        r: &mut Replica<'_, Noop>,
        client: &mut Memory,
        pool: &MessagePool,
        connection: &mut Option<Connection>,
        got: &mut Vec<Header>,
    ) {
        for _ in 0..20 {
            drain(io, r);
            while let Some(completion) = client.poll() {
                match completion {
                    Completion::Connected { result, .. } => {
                        let c = result.unwrap();
                        *connection = Some(c);
                        client.recv(3, c, pool.acquire().unwrap()).unwrap();
                    }
                    Completion::Received { buffer, result, .. } => {
                        let len = result.unwrap() as usize;
                        got.push(*Header::decode(&buffer.bytes()[..len]).unwrap());
                        client.recv(3, connection.unwrap(), buffer).unwrap();
                    }
                    _ => {}
                }
            }
        }
    }

    /// Sends `bytes` from `client` on `connection`.
    fn client_send(client: &mut Memory, pool: &MessagePool, connection: Connection, bytes: &[u8]) {
        let mut message = pool.acquire().unwrap();
        message.bytes_mut().unwrap()[..bytes.len()].copy_from_slice(bytes);
        client
            .send(2, connection, bytes.len() as u32, message)
            .unwrap();
    }

    /// Runs `r` and `peer`, a node standing in for a replica, until neither
    /// has more to do: `peer` takes the connections made to it and records
    /// the headers of the messages it receives, in order. Its receives are
    /// tagged with their connection.
    fn listen(
        io: &mut Memory,
        r: &mut Replica<'_, Noop>,
        peer: &mut Memory,
        pool: &MessagePool,
        got: &mut Vec<Header>,
    ) {
        for _ in 0..20 {
            drain(io, r);
            while let Some(completion) = peer.poll() {
                match completion {
                    Completion::Accepted { result: Ok(c), .. } => {
                        peer.recv(c.0, c, pool.acquire().unwrap()).unwrap();
                        peer.accept(0).unwrap();
                    }
                    Completion::Received {
                        tag,
                        buffer,
                        result: Ok(len),
                    } => {
                        got.push(*Header::decode(&buffer.bytes()[..len as usize]).unwrap());
                        peer.recv(tag, Connection(tag), buffer).unwrap();
                    }
                    _ => {}
                }
            }
        }
    }

    /// The view hint (T2.2.14): a backup answers a client's request with a
    /// pong whose view names the primary, drops a pong the client sends,
    /// and pushes the hint to that client when it starts a later view.
    #[test]
    fn a_backup_hints_the_view_to_a_client_and_pushes_it_when_a_view_starts() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        let mut client = Memory::new(&hub, Peer(7), [0; 4], 8, 7);
        client.connect(1, Peer(1)).unwrap();
        let (mut connection, mut got) = (None, Vec::new());
        exchange(
            &mut io,
            &mut r,
            &mut client,
            &pool,
            &mut connection,
            &mut got,
        );
        let c = connection.expect("connected");
        let (header, body) = request(b"hello");
        client_send(&mut client, &pool, c, &[header.as_bytes(), &body].concat());
        exchange(
            &mut io,
            &mut r,
            &mut client,
            &pool,
            &mut connection,
            &mut got,
        );
        let hint = |h: &Header| {
            (
                h.command(),
                h.view.get(),
                h.replica,
                h.op.get(),
                h.timestamp.get(),
            )
        };
        assert_eq!(
            got.iter().map(hint).collect::<Vec<_>>(),
            [(Some(Command::Pong), 0, 1, 0, 0)]
        );
        assert_eq!((r.op(), r.queued()), (0, 0), "a backup takes no request");
        // A pong from the client is not a clock sample.
        client_send(
            &mut client,
            &pool,
            c,
            &message(Command::Pong, CLUSTER, GROUP),
        );
        exchange(
            &mut io,
            &mut r,
            &mut client,
            &pool,
            &mut connection,
            &mut got,
        );
        assert_eq!(
            (r.dropped(Dropped::NotForReplica), r.received(Command::Pong)),
            (1, 0)
        );
        // Replica 1 becomes the primary of view 1, and pushes the hint.
        for from in [0, 2] {
            r.receive(&mut io, &sent(from, Command::StartViewChange, 1, 0, 0, &[]));
        }
        drain(&mut io, &mut r);
        r.receive(&mut io, &do_view_change(0, &[], 0, 0));
        exchange(
            &mut io,
            &mut r,
            &mut client,
            &pool,
            &mut connection,
            &mut got,
        );
        assert_eq!((r.status(), r.view()), (Status::Normal, 1));
        assert_eq!(
            got.iter().map(hint).collect::<Vec<_>>()[1..],
            [(Some(Command::Pong), 1, 1, 0, 0)]
        );
    }

    /// `Memory` with a wall clock the test sets.
    struct Wall(Memory, i64);

    impl granite_io::Storage for Wall {
        fn size(&self, zone: granite_io::Zone) -> u64 {
            self.0.size(zone)
        }

        fn read(
            &mut self,
            tag: Tag,
            zone: granite_io::Zone,
            offset: u64,
            len: u32,
            buffer: Message,
        ) -> Result<(), Full<Message>> {
            self.0.read(tag, zone, offset, len, buffer)
        }

        fn write(
            &mut self,
            tag: Tag,
            zone: granite_io::Zone,
            offset: u64,
            len: u32,
            buffer: Message,
        ) -> Result<(), Full<Message>> {
            self.0.write(tag, zone, offset, len, buffer)
        }

        fn fsync(&mut self, tag: Tag) -> Result<(), Full<()>> {
            self.0.fsync(tag)
        }

        fn grow_grid(&mut self, tag: Tag, size: u64) -> Result<(), Full<()>> {
            self.0.grow_grid(tag, size)
        }
    }

    impl Network for Wall {
        fn connect(&mut self, tag: Tag, to: Peer) -> Result<(), Full<()>> {
            self.0.connect(tag, to)
        }

        fn accept(&mut self, tag: Tag) -> Result<(), Full<()>> {
            self.0.accept(tag)
        }

        fn send(
            &mut self,
            tag: Tag,
            connection: Connection,
            len: u32,
            buffer: Message,
        ) -> Result<(), Full<Message>> {
            self.0.send(tag, connection, len, buffer)
        }

        fn recv(
            &mut self,
            tag: Tag,
            connection: Connection,
            buffer: Message,
        ) -> Result<(), Full<Message>> {
            self.0.recv(tag, connection, buffer)
        }

        fn close(&mut self, connection: Connection) {
            self.0.close(connection)
        }
    }

    impl granite_io::Time for Wall {
        fn monotonic(&self) -> u64 {
            self.0.monotonic()
        }

        fn realtime(&self) -> i64 {
            self.1
        }
    }

    impl granite_io::Random for Wall {
        fn next_u64(&mut self) -> u64 {
            self.0.next_u64()
        }
    }

    impl Io for Wall {
        fn poll(&mut self) -> Option<Completion> {
            self.0.poll()
        }
    }

    /// Each byte of a body is an event.
    struct Bytes;

    impl StateMachine for Bytes {
        fn execute(&mut self, _: u64, _: u64, _: Operation, _: &[u8], _: &mut [u8]) -> u32 {
            0
        }

        fn events(&self, _: Operation, body: &[u8]) -> u64 {
            body.len() as u64
        }
    }

    /// Document 02 section 6: a prepare's timestamp is at least the previous
    /// one plus its batch size, so a wall clock that steps back never
    /// lowers it, and each event keeps a timestamp of its own.
    #[test]
    fn a_wall_clock_stepping_back_never_lowers_a_timestamp() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Wall(Memory::new(&hub, Peer(0), zones(), 64, 0), 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: vec![Peer(0)],
        };
        // A group of one: its own clock is a replication quorum of clocks.
        let mut r = Replica::new(&mut io, config, Bytes, &pool);
        let mut timestamps = Vec::new();
        for (wall, body) in [
            (5_000, &b"abc"[..]),
            (1_000, b"de"),
            (1_000, b"f"),
            (9_000, b"g"),
        ] {
            io.1 = wall;
            let (header, body) = request(body);
            r.request(&mut io, &header, &body).unwrap();
            while let Some(completion) = io.poll() {
                r.complete(&mut io, completion);
            }
            timestamps.push(r.prepare_header(r.op()).unwrap().timestamp.get());
        }
        assert_eq!(timestamps, [5_000, 5_003, 5_005, 9_000]);
        assert_eq!(r.commit_min(), 4, "executed, asserting invariant 5");
    }

    /// A sealed message of `command` from replica `from` in view `view`,
    /// with `op`, `commit` and `body`.
    fn sent(from: u8, command: Command, view: u32, op: u64, commit: u64, body: &[u8]) -> Vec<u8> {
        let mut header = Header::new_zeroed();
        header.cluster = CLUSTER.into();
        header.group = GROUP.into();
        header.replica = from;
        header.command = command as u8;
        header.version = VERSION;
        header.view = view.into();
        header.op = op.into();
        header.commit = commit.into();
        header.seal(body);
        [header.as_bytes(), body].concat()
    }

    /// A do_view_change of view 1 from replica `from`, whose log of view 0
    /// is `log`, with op `durable` its highest durable one and the slots of
    /// `faulty` (a bit per header) unreadable.
    fn do_view_change(from: u8, log: &[Vec<u8>], durable: u64, faulty: u64) -> Vec<u8> {
        let mut body = [0u64, durable, faulty].map(u64::to_le_bytes).concat();
        for prepare in log {
            body.extend_from_slice(&prepare[..HEADER]);
        }
        sent(from, Command::DoViewChange, 1, log.len() as u64, 0, &body)
    }

    /// Replica 1 of 3, with an empty log, once votes from replicas 0 and 2
    /// moved it to view 1, of which it is the primary, and its own
    /// do_view_change is recorded.
    fn new_primary<'a>(io: &mut Memory, pool: &'a MessagePool) -> Replica<'a, Noop> {
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(io, config, Noop, pool);
        drain(io, &mut r);
        r.receive(io, &sent(0, Command::StartViewChange, 1, 0, 0, &[]));
        assert_eq!(r.status(), Status::Normal, "one vote moves no replica");
        r.receive(io, &sent(2, Command::StartViewChange, 1, 0, 0, &[]));
        assert_eq!((r.status(), r.view()), (Status::ViewChange, 1));
        // Nothing of view 1 goes out before the view is durable.
        assert!(!r.dvc_sent && r.sent_views() == (0, 0));
        drain(io, &mut r);
        assert_eq!(r.superblock.record().unwrap().vsr.view, 1);
        assert!(r.dvc_sent && r.dvcs[1].present);
        r
    }

    /// Op 1 was written on replicas 0 and 2, so it may have committed, and
    /// both slots are now faulty: their durable prefix ends before it, as
    /// after recovery, so only the faulty slot keeps them from nacking.
    /// Replica 1 never had it. No nack quorum can exist, so the view change
    /// waits, and nothing is truncated.
    #[test]
    fn an_op_corrupt_everywhere_that_may_have_committed_blocks_the_view_change() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let mut r = new_primary(&mut io, &pool);
        let log = [prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a")];
        for replica in [0, 2] {
            r.receive(&mut io, &do_view_change(replica, &log, 0, 0b1));
            drain(&mut io, &mut r);
        }
        assert_eq!(
            (r.status(), r.view(), r.log_view(), r.op()),
            (Status::ViewChange, 1, 0, 0)
        );
        assert_eq!((r.truncations(), r.repairs()), (0, 1));
        assert_eq!(r.superblock.record().unwrap().vsr.log_view, 0);
    }

    /// The same, but replica 0's slot is not faulty: it never made op 1
    /// durable. With replica 1's own nack that is a nack quorum, so op 1 is
    /// truncated and the view starts.
    #[test]
    fn a_nack_quorum_truncates_the_op_and_the_view_starts() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let mut r = new_primary(&mut io, &pool);
        let log = [prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a")];
        r.receive(&mut io, &do_view_change(2, &log, 0, 0b1));
        drain(&mut io, &mut r);
        assert_eq!(r.status(), Status::ViewChange, "one nack is not a quorum");
        r.receive(&mut io, &do_view_change(0, &log, 0, 0));
        drain(&mut io, &mut r);
        assert_eq!(
            (r.status(), r.view(), r.log_view(), r.op()),
            (Status::Normal, 1, 1, 0)
        );
        let c = Header::decode(&log[0]).unwrap().checksum.get();
        assert_eq!(
            r.truncated().iter().copied().collect::<Vec<_>>(),
            [(1, c, 1)]
        );
        let vsr = &r.superblock.record().unwrap().vsr;
        assert_eq!((vsr.view, vsr.log_view), (1, 1));
    }

    /// A node that accepts connections and keeps every message it receives.
    struct Listener {
        io: Memory,
        got: Vec<Vec<u8>>,
    }

    impl Listener {
        fn new(hub: &Hub, peer: u64) -> Listener {
            let mut io = Memory::new(hub, Peer(peer), [0; 4], 64, peer);
            io.accept(0).unwrap();
            Listener {
                io,
                got: Vec::new(),
            }
        }

        fn pump(&mut self, pool: &MessagePool) {
            while let Some(completion) = self.io.poll() {
                match completion {
                    Completion::Accepted {
                        result: Ok(connection),
                        ..
                    } => {
                        let buffer = pool.acquire().unwrap();
                        self.io.recv(connection.0, connection, buffer).unwrap();
                        self.io.accept(0).unwrap();
                    }
                    Completion::Received {
                        tag,
                        buffer,
                        result: Ok(len),
                    } => {
                        self.got.push(buffer.bytes()[..len as usize].to_vec());
                        self.io.recv(tag, Connection(tag), buffer).unwrap();
                    }
                    _ => {}
                }
            }
        }

        /// The messages of `command` received, as (op, body).
        fn of(&self, command: Command) -> Vec<(u64, Vec<u8>)> {
            self.got
                .iter()
                .map(|bytes| (Header::decode(bytes).unwrap(), bytes))
                .filter(|(h, _)| h.command() == Some(command))
                .map(|(h, bytes)| (h.op.get(), bytes[HEADER..].to_vec()))
                .collect()
        }
    }

    /// A new primary that lacks a prepare its selected log holds, which no
    /// nack quorum lets it truncate, asks for it by (op, checksum), refuses
    /// another prepare at that op, takes the right one and starts its view.
    #[test]
    fn a_new_primary_repairs_a_prepare_it_lacks_and_refuses_a_wrong_one() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let mut r = new_primary(&mut io, &pool);
        let root = checksum(&CLUSTER.to_le_bytes());
        let log = [prepare(1, root, b"a")];
        let c = Header::decode(&log[0]).unwrap().checksum.get();
        for replica in [0, 2] {
            r.receive(&mut io, &do_view_change(replica, &log, 1, 0));
            drain(&mut io, &mut r);
        }
        assert_eq!((r.status(), r.op()), (Status::ViewChange, 0));
        assert_eq!(r.need(), Some(Need::Prepare { op: 1, checksum: c }));
        assert!(r.run(&mut io, Class::Repair), "the request goes out");
        assert!(!r.run(&mut io, Class::Repair), "one at a time");
        let wrong = prepare(1, root, b"b");
        r.receive(&mut io, &wrong);
        drain(&mut io, &mut r);
        assert_eq!(r.op(), 0, "a prepare with another checksum is refused");
        r.receive(&mut io, &log[0]);
        drain(&mut io, &mut r);
        assert_eq!(
            (r.status(), r.view(), r.log_view(), r.op()),
            (Status::Normal, 1, 1, 1)
        );
        assert_eq!((r.repaired(), r.truncations()), (1, 0));
    }

    /// The new primary of the case above, with replica 2's slot faulty and
    /// so no nack from its do_view_change: a nack_prepare from replica 0,
    /// with its own, is a nack quorum, and the op is truncated.
    #[test]
    fn a_nack_prepare_counts_toward_the_nack_quorum() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let mut r = new_primary(&mut io, &pool);
        let log = [prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a")];
        let c = Header::decode(&log[0]).unwrap().checksum.get();
        r.receive(&mut io, &do_view_change(2, &log, 0, 0b1));
        drain(&mut io, &mut r);
        assert_eq!(r.status(), Status::ViewChange);
        r.receive(
            &mut io,
            &sent(0, Command::NackPrepare, 1, 1, 0, &c.to_le_bytes()),
        );
        drain(&mut io, &mut r);
        assert_eq!(
            (r.status(), r.view(), r.log_view(), r.op()),
            (Status::Normal, 1, 1, 0)
        );
        assert_eq!(
            r.truncated().iter().copied().collect::<Vec<_>>(),
            [(1, c, 1)]
        );
    }

    /// Replica 2 of 3, a backup of view 0 holding ops 1 to 3 executed, so in
    /// its WAL only, once votes from replicas 0 and 1 moved it to the view
    /// change of view 1, whose primary is replica 1.
    fn in_view_change<'a>(
        io: &mut Memory,
        pool: &'a MessagePool,
    ) -> (Replica<'a, Noop>, Vec<u128>) {
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 2,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(io, config, Noop, pool);
        drain(io, &mut r);
        let mut checksums = vec![checksum(&CLUSTER.to_le_bytes())];
        for op in 1..=3 {
            let p = prepare(op, checksums[op as usize - 1], &[op as u8]);
            checksums.push(Header::decode(&p).unwrap().checksum.get());
            r.receive(io, &p);
            drain(io, &mut r);
        }
        r.receive(io, &sent(0, Command::Commit, 0, 0, 3, &[]));
        drain(io, &mut r);
        assert_eq!((r.op(), r.commit_min(), r.pipeline()), (3, 3, 0));
        for from in [0, 1] {
            r.receive(io, &sent(from, Command::StartViewChange, 1, 0, 0, &[]));
        }
        drain(io, &mut r);
        assert_eq!((r.status(), r.view()), (Status::ViewChange, 1));
        (r, checksums)
    }

    /// Replica 2 of 3 with an empty log in status recovering_head, as a
    /// restart with an uncertain head leaves it.
    fn uncertain<'a>(io: &mut Memory, pool: &'a MessagePool) -> Replica<'a, Noop> {
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 2,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(io, config, Noop, pool);
        drain(io, &mut r);
        (r.status, r.nonce) = (Status::RecoveringHead, 1);
        r.arm(granite_io::Time::monotonic(io));
        r
    }

    /// A replica in recovering_head takes no part in a view change and
    /// acknowledges nothing: it runs no timeout, drops votes, do_view_change
    /// and prepares by status, and answers no request_prepare with a nack,
    /// so here it sends no start_view_change, do_view_change, prepare_ok or
    /// nack_prepare. It votes only to bring the group up to its own view
    /// (`recovering_head_ahead_of_the_group_votes_it_forward`).
    #[test]
    fn a_replica_in_recovering_head_sends_no_do_view_change_and_no_prepare_ok() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = uncertain(&mut io, &pool);
        assert!(
            r.timeouts().iter().all(|t| t.deadline().is_none()),
            "it never votes"
        );
        let root = checksum(&CLUSTER.to_le_bytes());
        for from in [0, 1] {
            r.receive(&mut io, &sent(from, Command::StartViewChange, 1, 0, 0, &[]));
        }
        r.receive(&mut io, &do_view_change(0, &[], 0, 0));
        r.receive(&mut io, &prepare(1, root, b"a"));
        let c = Header::decode(&prepare(1, root, b"a"))
            .unwrap()
            .checksum
            .get();
        r.receive(
            &mut io,
            &sent(1, Command::RequestPrepare, 1, 1, 0, &c.to_le_bytes()),
        );
        drain(&mut io, &mut r);
        assert_eq!(
            (r.status(), r.view(), r.dropped(Dropped::WrongStatus)),
            (Status::RecoveringHead, 0, 4),
            "a request_prepare is answered, never with a nack"
        );
        for command in [
            Command::StartViewChange,
            Command::DoViewChange,
            Command::PrepareOk,
            Command::NackPrepare,
        ] {
            assert_eq!(r.sent(command), 0, "{command:?}");
        }
    }

    /// The replica's assertions back the test above: one in recovering_head
    /// that would send a do_view_change, or acknowledge a prepare, stops.
    #[test]
    #[should_panic(expected = "a replica in recovering_head sends DoViewChange")]
    fn a_replica_in_recovering_head_that_sends_a_do_view_change_stops() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = uncertain(&mut io, &pool);
        let mut header = r.header(Command::DoViewChange);
        let message = r.message(&mut header).unwrap();
        r.send(&mut io, 1, &message);
    }

    #[test]
    #[should_panic(expected = "an uncertain head acknowledges nothing")]
    fn a_replica_in_recovering_head_that_acknowledges_stops() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let (mut r, _) = in_view_change(&mut io, &pool);
        r.status = Status::RecoveringHead;
        r.acknowledge(&mut io, 3);
    }

    /// A replica in recovering_head whose durable view is past the group's
    /// votes for the view after its own when its start_view request finds a
    /// primary of an earlier view, so that the others join its view; it
    /// stays in recovering_head.
    #[test]
    fn recovering_head_ahead_of_the_group_votes_it_forward() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = uncertain(&mut io, &pool);
        r.view = 1;
        r.receive(&mut io, &sent(0, Command::StartView, 0, 0, 0, &[]));
        assert_eq!(
            (r.status(), r.view(), r.sent(Command::StartViewChange)),
            (Status::RecoveringHead, 1, 2) // One to each peer.
        );
        assert_eq!(r.sent(Command::DoViewChange), 0);
    }

    /// Edge recovering_head -> view_change -> normal: a start_view of a
    /// later view from its primary fixes the head; the replica checks its
    /// log against the headers, makes the view durable and takes status
    /// normal in that view.
    #[test]
    fn recovering_head_adopts_a_start_view_and_takes_status_normal() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = uncertain(&mut io, &pool);
        assert_eq!(
            r.need(),
            Some(Need::StartView),
            "it asks for the start_view"
        );
        r.receive(&mut io, &sent(1, Command::StartView, 1, 0, 0, &[]));
        assert_eq!(
            (r.status(), r.view(), r.log_view()),
            (Status::ViewChange, 1, 1)
        );
        assert_eq!(
            r.superblock.record().unwrap().vsr.view,
            0,
            "not durable yet"
        );
        drain(&mut io, &mut r);
        assert_eq!((r.status(), r.view(), r.log_view()), (Status::Normal, 1, 1));
        let vsr = &r.superblock.record().unwrap().vsr;
        assert_eq!((vsr.view, vsr.log_view), (1, 1));
    }

    /// Replica 2 acknowledged ops 1 and 2 of view 0 and restarts with an
    /// uncertain head. A start_view of view 0 from before op 2 would cut
    /// its log to op 1, and it would then nack op 2, which may have
    /// committed: it adopts only the answer to a request it sent since.
    #[test]
    fn recovering_head_adopts_no_start_view_of_its_view_from_before_the_restart() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = uncertain(&mut io, &pool);
        r.status = Status::Normal;
        let mut parent = checksum(&CLUSTER.to_le_bytes());
        let mut body = Vec::new();
        for op in 1..=2 {
            let p = prepare(op, parent, &[op as u8]);
            body.extend_from_slice(&p[..HEADER]);
            parent = Header::decode(&p).unwrap().checksum.get();
            r.receive(&mut io, &p);
            drain(&mut io, &mut r);
        }
        assert_eq!((r.op(), r.acknowledged()), (2, 2));
        (r.status, r.written, r.nonce) = (Status::RecoveringHead, 3, 7);
        // One the primary broadcast, or that answered an earlier request.
        for nonce in [0, 6] {
            let old = sent(0, Command::StartView, 0, 1, 0, &body[..HEADER]);
            let mut header = *Header::decode(&old).unwrap();
            header.timestamp = nonce.into();
            header.seal(&body[..HEADER]);
            r.receive(&mut io, &[header.as_bytes(), &body[..HEADER]].concat());
            drain(&mut io, &mut r);
            assert_eq!((r.status(), r.op()), (Status::RecoveringHead, 2));
            assert!(!r.nacks(2, parent), "it acknowledged op 2");
        }
        let answer = sent(0, Command::StartView, 0, 2, 0, &body);
        let mut header = *Header::decode(&answer).unwrap();
        header.timestamp = 7.into();
        header.seal(&body);
        r.receive(&mut io, &[header.as_bytes(), &body[..]].concat());
        drain(&mut io, &mut r);
        assert_eq!((r.status(), r.op()), (Status::Normal, 2));
    }

    /// A start_view that waits for a connection to open reaches replica 2
    /// after a later op, which ring replication sent to replica 1 alone, so
    /// one the replica takes can be older than an op it acknowledged. It
    /// carries back the nonce of the request it answers.
    #[test]
    fn a_start_view_carries_back_the_nonce_of_its_request() {
        let (hub, pool) = (Hub::new(), MessagePool::new(64));
        let mut peer = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let mut r = replica(&mut io, &pool);
        drain(&mut io, &mut r);
        r.receive(&mut io, &message(Command::Pong, CLUSTER, GROUP));
        let mut ask = *Header::decode(&sent(2, Command::RequestStartView, 0, 0, 0, &[])).unwrap();
        ask.timestamp = 7.into();
        ask.seal(&[]);
        r.receive(&mut io, ask.as_bytes());
        let (header, body) = request(b"x");
        assert_eq!(r.request(&mut io, &header, &body), Ok(()));
        drain(&mut io, &mut r);
        assert_eq!(r.op(), 1);
        peer.accept(0).unwrap();
        let mut got = Vec::new();
        listen(&mut io, &mut r, &mut peer, &pool, &mut got);
        let answers: Vec<(u64, u64)> = (got.iter())
            .filter(|h| h.command() == Some(Command::StartView))
            .map(|h| (h.op.get(), h.timestamp.get()))
            .collect();
        assert_eq!(answers, [(0, 7)], "from before op 1");
    }

    /// A replica whose WAL kept prepares past its log, as a restart with an
    /// uncertain head leaves them, repairs those ops from its own copies
    /// when no peer answers: each read of a kept copy is taken into the log
    /// as a peer's answer is, not dropped for the size of its buffer.
    #[test]
    fn a_replica_repairs_its_log_from_the_copies_its_wal_kept() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 2,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let mut checksums = vec![checksum(&CLUSTER.to_le_bytes())];
        let mut headers = Vec::new();
        for op in 1..=3 {
            let p = prepare(op, checksums[op as usize - 1], &[op as u8]);
            headers.push(*Header::decode(&p).unwrap());
            checksums.push(headers[op as usize - 1].checksum.get());
            r.receive(&mut io, &p);
            drain(&mut io, &mut r);
        }
        assert_eq!(r.op(), 3);
        // The log ends at op 1; the WAL keeps ops 2 and 3 past it.
        r.wal.rewind(1, checksums[1]);
        r.pipeline.clear();
        (r.op, r.appended, r.durable, r.parent) = (1, 1, 1, checksums[1]);
        r.log_headers.extend(headers[1..].iter().copied());
        assert!(r.kept(2, checksums[2]) && r.kept(3, checksums[3]));
        for _ in 0..2 {
            r.repair_sent = false;
            assert!(r.repair(&mut io), "it asks a peer, and reads its copy");
            drain(&mut io, &mut r);
        }
        assert_eq!((r.op(), r.dropped(Dropped::Invalid)), (3, 0));
    }

    /// A replica nacks a prepare it never wrote, or another one than it
    /// holds at that op; a slot a read found damaged answers nothing, nor
    /// does a prepare it holds whose read is still to come.
    #[test]
    fn a_damaged_slot_is_never_nacked() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let (mut r, checksums) = in_view_change(&mut io, &pool);
        let ask = |op: u64, c: u128| sent(1, Command::RequestPrepare, 1, op, 0, &c.to_le_bytes());
        r.set_faulty(2, true);
        r.receive(&mut io, &ask(2, checksums[2]));
        r.receive(&mut io, &ask(2, 7));
        assert_eq!((r.nacks_sent(), io.ready()), (0, 0), "silence");
        r.receive(&mut io, &ask(3, 7));
        r.receive(&mut io, &ask(5, 7));
        assert_eq!(r.nacks_sent(), 2);
        r.receive(&mut io, &ask(1, checksums[1]));
        assert_eq!(r.nacks_sent(), 2, "a prepare held is read, not nacked");
    }

    /// A slot a read found damaged neither answers nor nacks; a peer's copy
    /// of its prepare is written back, and the slot is whole again.
    #[test]
    fn a_damaged_slot_is_written_again_from_a_peers_copy() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let (mut r, checksums) = in_view_change(&mut io, &pool);
        r.set_faulty(2, true);
        assert_eq!(
            r.need(),
            Some(Need::Prepare {
                op: 2,
                checksum: checksums[2]
            })
        );
        r.receive(&mut io, &prepare(2, checksums[1], &[2]));
        drain(&mut io, &mut r);
        assert_eq!((r.faulty(), r.repaired(), r.need()), (0, 1, None));
    }

    /// A backup that sees a prepare past its log's end asks for the
    /// start_view, takes the primary's last headers from it, and repairs the
    /// prepare between, refusing one with another checksum.
    #[test]
    fn a_backup_repairs_a_gap_from_the_primarys_headers() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let p1 = prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a");
        let c1 = Header::decode(&p1).unwrap().checksum.get();
        let p2 = prepare(2, c1, b"b");
        let c2 = Header::decode(&p2).unwrap().checksum.get();
        let p3 = prepare(3, c2, b"c");
        r.receive(&mut io, &p1);
        r.receive(&mut io, &p3);
        drain(&mut io, &mut r);
        assert_eq!((r.op(), r.need()), (1, Some(Need::StartView)));
        let body = [&p1[..HEADER], &p2[..HEADER], &p3[..HEADER]].concat();
        r.receive(&mut io, &sent(0, Command::StartView, 0, 3, 1, &body));
        assert_eq!(
            (r.log_head(), r.need()),
            (
                3,
                Some(Need::Prepare {
                    op: 2,
                    checksum: c2
                })
            )
        );
        r.receive(&mut io, &prepare(2, c1, b"x"));
        assert_eq!(r.op(), 1, "a prepare with another checksum is refused");
        r.receive(&mut io, &p2);
        r.receive(&mut io, &p3);
        drain(&mut io, &mut r);
        assert_eq!(
            (r.op(), r.durable(), r.commit_min(), r.need()),
            (3, 3, 1, None)
        );
    }

    /// A backup far behind its primary's log keeps a request_prepare in
    /// flight for each free slot of its pipeline, asks for the next op as
    /// each answer is taken, and asks for no op twice; a replica serving a
    /// peer that catches up answers each of its requests.
    #[test]
    fn a_backup_catching_up_keeps_a_pipeline_of_repairs_in_flight() {
        let (hub, pool) = (Hub::new(), MessagePool::new(64));
        let mut peer = Memory::new(&hub, Peer(2), zones(), 64, 2);
        peer.accept(0).unwrap();
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let n = PIPELINE as u64 + 4;
        let mut parent = checksum(&CLUSTER.to_le_bytes());
        let log: Vec<Vec<u8>> = (1..=n)
            .map(|op| {
                let p = prepare(op, parent, &[op as u8]);
                parent = Header::decode(&p).unwrap().checksum.get();
                p
            })
            .collect();
        let headers: Vec<u8> = log.iter().flat_map(|p| p[..HEADER].to_vec()).collect();
        r.receive(&mut io, &log[0]);
        drain(&mut io, &mut r);
        r.receive(&mut io, &sent(0, Command::StartView, 0, n, n, &headers));
        drain(&mut io, &mut r);
        let asks = |r: &mut Replica<'_, Noop>, io: &mut Memory| {
            while r.run(io, Class::Repair) {}
            r.sent(Command::RequestPrepare)
        };
        assert_eq!((r.op(), r.pipeline()), (1, 0));
        assert_eq!(
            asks(&mut r, &mut io),
            PIPELINE as u64,
            "a pipeline in flight"
        );
        r.receive(&mut io, &log[1]);
        drain(&mut io, &mut r);
        assert_eq!(
            asks(&mut r, &mut io),
            PIPELINE as u64 + 1,
            "one more per answer"
        );
        for p in &log[2..] {
            r.receive(&mut io, p);
            drain(&mut io, &mut r);
            asks(&mut r, &mut io);
        }
        assert_eq!(r.op(), n);
        assert_eq!(asks(&mut r, &mut io), n - 1, "no op asked for twice");
        // Serving a peer that catches up in turn: a read per op asked for.
        let answers = r.sent(Command::Prepare);
        for (op, p) in (1..=4).zip(&log) {
            let c = Header::decode(p).unwrap().checksum.get();
            r.receive(
                &mut io,
                &sent(2, Command::RequestPrepare, 0, op, 0, &c.to_le_bytes()),
            );
        }
        drain(&mut io, &mut r);
        assert_eq!(
            r.sent(Command::Prepare),
            answers + 4,
            "all four are answered"
        );
        // The reads complete in any order; the answers go out in the order
        // asked, as the peer takes only the op after its log's end.
        let mut got = Vec::new();
        listen(&mut io, &mut r, &mut peer, &pool, &mut got);
        let ops: Vec<u64> = (got.iter())
            .filter(|h| h.command() == Some(Command::Prepare))
            .map(|h| h.op.get())
            .collect();
        assert!(ops.len() >= 4, "{ops:?}");
        assert_eq!(ops[ops.len() - 4..], [1, 2, 3, 4]);
    }

    /// Backup 1 of 3 hands a prepare of its primary that it cannot take,
    /// its pipeline full or the op after a gap, to replica 2, the next of
    /// the ring; replica 2, the last, hands it to no one.
    #[test]
    fn a_backup_forwards_a_prepare_it_cannot_take() {
        let (hub, pool) = (Hub::new(), MessagePool::new(64));
        let backup = |io: &mut Memory, replica: u8| {
            let config = Config {
                cluster: CLUSTER,
                group: GROUP,
                replica,
                peers: (0..3).map(Peer).collect(),
            };
            Replica::new(io, config, Noop, &pool)
        };
        let mut parent = checksum(&CLUSTER.to_le_bytes());
        let log: Vec<Vec<u8>> = (1..=PIPELINE as u64 + 1)
            .map(|op| {
                let p = prepare(op, parent, &[op as u8]);
                parent = Header::decode(&p).unwrap().checksum.get();
                p
            })
            .collect();
        let mut peer = Memory::new(&hub, Peer(2), zones(), 64, 2);
        peer.accept(0).unwrap();
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let mut r = backup(&mut io, 1);
        drain(&mut io, &mut r);
        for p in &log[..PIPELINE] {
            r.receive(&mut io, p);
            drain(&mut io, &mut r);
        }
        assert_eq!(r.pipeline(), PIPELINE, "nothing commits");
        let before = r.sent(Command::Prepare);
        r.receive(&mut io, &log[PIPELINE]);
        assert_eq!((r.op(), r.refused()), (PIPELINE as u64, 1), "full");
        assert_eq!(r.sent(Command::Prepare), before + 1, "forwarded");
        let mut got = Vec::new();
        listen(&mut io, &mut r, &mut peer, &pool, &mut got);
        let last = got.iter().rfind(|h| h.command() == Some(Command::Prepare));
        assert_eq!(
            last.map(|h| h.op.get()),
            Some(PIPELINE as u64 + 1),
            "to replica 2"
        );
        // A backup with a gap before the op.
        let (hub, pool2) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool2);
        drain(&mut io, &mut r);
        r.receive(&mut io, &log[1]);
        assert_eq!(
            (r.op(), r.sent(Command::Prepare)),
            (0, 1),
            "a gap: forwarded"
        );
        // Replica 2 hands on neither, taken or not.
        let mut io = Memory::new(&Hub::new(), Peer(2), zones(), 64, 2);
        let mut last = backup(&mut io, 2);
        drain(&mut io, &mut last);
        last.receive(&mut io, &log[0]);
        last.receive(&mut io, &log[PIPELINE]);
        drain(&mut io, &mut last);
        assert_eq!((last.op(), last.sent(Command::Prepare)), (1, 0));
    }

    /// The primary of ring replication falls back to sending a prepare
    /// directly only while fewer backups than a replication quorum less one
    /// acknowledged it: one that waits on the primary's own write is not
    /// sent again.
    #[test]
    fn the_fallback_waits_only_on_the_ring() {
        for acked in [false, true] {
            let (hub, pool) = (Hub::new(), MessagePool::new(24));
            let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
            let mut r = replica(&mut io, &pool);
            r.receive(&mut io, &message(Command::Pong, CLUSTER, GROUP));
            let (header, body) = request(b"x");
            assert_eq!(r.request(&mut io, &header, &body), Ok(()));
            // The primary's own write of op 1 is still in flight.
            assert_eq!((r.op(), r.durable(), r.sent(Command::Prepare)), (1, 0, 1));
            if acked {
                let mut ok = Header::new_zeroed();
                ok.cluster = CLUSTER.into();
                ok.group = GROUP.into();
                ok.replica = 1;
                ok.command = Command::PrepareOk as u8;
                ok.version = VERSION;
                ok.op = 1.into();
                ok.seal(&[]);
                r.receive(&mut io, ok.as_bytes());
            }
            assert_eq!(r.commit_max(), 0);
            for _ in 0..RING_FALLBACK_TICKS {
                r.fall_back(&mut io);
            }
            let again = if acked { 0 } else { 2 };
            assert_eq!(r.sent(Command::Prepare), 1 + again, "acked {acked}");
        }
    }

    /// A prepare that answers the backup's repair ends neither its
    /// suspicion nor its vote, and the ring does not carry it on: another
    /// replica may serve it long after the primary failed. A commit or a
    /// newer prepare of the primary ends them, and the newer prepare goes on
    /// to the next replica of the ring.
    #[test]
    fn a_repair_answer_does_not_end_the_suspicion_of_the_primary() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let p1 = prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a");
        let c1 = Header::decode(&p1).unwrap().checksum.get();
        let p2 = prepare(2, c1, b"b");
        let c2 = Header::decode(&p2).unwrap().checksum.get();
        let p3 = prepare(3, c2, b"c");
        r.receive(&mut io, &p1);
        drain(&mut io, &mut r);
        r.asked = 2; // The request_prepare for op 2 is out.
        let suspects = |r: &mut Replica<'_, Noop>| {
            r.suspicion.stop();
            r.voting = true;
        };
        suspects(&mut r);
        let forwarded = r.sent(Command::Prepare);
        r.receive(&mut io, &p2);
        assert_eq!(r.op(), 2, "the answer repairs");
        assert_eq!((r.suspicion.deadline(), r.voting), (None, true));
        assert_eq!(r.sent(Command::Prepare), forwarded);
        for message in [sent(0, Command::Commit, 0, 0, 1, &[]), p3] {
            suspects(&mut r);
            r.receive(&mut io, &message);
            assert!(r.suspicion.deadline().is_some() && !r.voting);
        }
        assert_eq!(r.sent(Command::Prepare), forwarded + 1, "p3 goes on");
    }

    /// A late copy of an op the backup holds ends no suspicion either, when
    /// its latest repair asked for an op below it: a damaged slot's.
    #[test]
    fn a_late_answer_for_an_op_held_does_not_end_the_suspicion() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let mut parent = checksum(&CLUSTER.to_le_bytes());
        let log: Vec<Vec<u8>> = (1..=3)
            .map(|op| {
                let p = prepare(op, parent, &[op as u8]);
                parent = Header::decode(&p).unwrap().checksum.get();
                p
            })
            .collect();
        for p in &log {
            r.receive(&mut io, p);
        }
        drain(&mut io, &mut r);
        assert_eq!(r.op(), 3);
        r.asked = 1; // The latest request_prepare: op 1's damaged slot.
        r.suspicion.stop();
        r.voting = true;
        r.receive(&mut io, &log[1]);
        assert_eq!((r.suspicion.deadline(), r.voting), (None, true));
    }

    /// A new primary that cuts its log keeps none of its headers past it
    /// that the selected log does not name: blocked on a nack, then moved
    /// on to the next view, it reports a log whose headers chain.
    #[test]
    fn an_install_drops_the_headers_the_selected_log_does_not_name() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let p1 = prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a");
        let c1 = Header::decode(&p1).unwrap().checksum.get();
        let p2 = prepare(2, c1, b"b");
        let c2 = Header::decode(&p2).unwrap().checksum.get();
        r.receive(&mut io, &p1);
        r.receive(&mut io, &p2);
        drain(&mut io, &mut r);
        // The primary's next header, whose prepare is still to come.
        r.log_headers
            .push_back(*Header::decode(&prepare(3, c2, b"c")).unwrap());
        assert_eq!((r.op(), r.log_head()), (2, 3));
        r.join(&mut io, 1);
        drain(&mut io, &mut r);
        // Replica 0 holds a longer log of view 0 that differs from op 2.
        let mut other = vec![p1];
        for op in 2..=4 {
            let parent = Header::decode(&other[op as usize - 2])
                .unwrap()
                .checksum
                .get();
            other.push(prepare(op, parent, b"x"));
        }
        r.receive(&mut io, &do_view_change(0, &other, 4, 0));
        drain(&mut io, &mut r);
        assert_eq!((r.status(), r.log_view()), (Status::ViewChange, 0));
        assert_eq!(
            (r.op(), r.log_head()),
            (1, 1),
            "op 2 is cut, header 3 dropped"
        );
        r.join(&mut io, 2);
        drain(&mut io, &mut r);
        assert_eq!((r.view(), r.log_head()), (2, 1));
    }

    /// Seed 291's shape: a new primary that holds headers past a gap in its
    /// log, from a start_view of an earlier view, cuts the last of them that
    /// the selected log (of a later log_view, the same head) names
    /// otherwise. Blocked on repair, it moves on to a later view: the log it
    /// persists and reports there still reaches the selected log's head.
    #[test]
    fn a_new_primary_that_cuts_its_headers_keeps_the_selected_logs() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        let mut io = Memory::new(&hub, Peer(1), zones(), 64, 1);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 1,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let p1 = prepare(1, checksum(&CLUSTER.to_le_bytes()), b"a");
        let c1 = Header::decode(&p1).unwrap().checksum.get();
        r.receive(&mut io, &p1);
        r.receive(&mut io, &prepare(2, c1, b"b"));
        drain(&mut io, &mut r);
        r.receive(&mut io, &sent(0, Command::Commit, 0, 0, 2, &[]));
        drain(&mut io, &mut r);
        assert_eq!((r.op(), r.commit_min()), (2, 2));
        // Headers 70 to 133 past a gap; the selected log names 130 on
        // otherwise.
        let chain = |from: u64, parent: u128, body: &[u8]| {
            let mut headers: Vec<Header> = Vec::new();
            for op in from..=133 {
                let parent = headers.last().map_or(parent, |h| h.checksum.get());
                headers.push(*Header::decode(&prepare(op, parent, body)).unwrap());
            }
            headers
        };
        let own = chain(70, 7, b"a");
        let mut selected = own[..60].to_vec();
        selected.extend(chain(130, own[59].checksum.get(), b"x"));
        r.log_headers.extend(own.iter().copied());
        assert_eq!(r.log_head(), 133);
        r.join(&mut io, 4);
        drain(&mut io, &mut r);
        let mut body = [1u64, 133, 0].map(u64::to_le_bytes).concat();
        for header in &selected {
            body.extend_from_slice(header.as_bytes());
        }
        r.receive(&mut io, &sent(0, Command::DoViewChange, 4, 133, 0, &body));
        drain(&mut io, &mut r);
        assert_eq!(
            (r.status(), r.log_view(), r.op()),
            (Status::ViewChange, 0, 2)
        );
        assert_eq!(r.log_head(), 133, "blocked on repair, the window held");
        // The next view whose primary it is: its own do_view_change there,
        // and the headers persisted with it, reach op 133 of the selected log.
        r.join(&mut io, 7);
        drain(&mut io, &mut r);
        let dvc = &r.dvcs[1];
        assert!(dvc.present);
        assert_eq!((dvc.log_view, dvc.op), (0, 133));
        assert_eq!(dvc.headers.last(), selected.last());
        let vsr = &r.superblock.record().unwrap().vsr;
        assert_eq!((vsr.view, vsr.log_view), (7, 0));
        let last = Header::decode(vsr.headers.last().unwrap()).unwrap();
        assert_eq!(Some(last), selected.last());
    }

    /// A request for an op outside the WAL window is answered "not
    /// available", a headers message with none; one inside it is answered
    /// with the prepare, read from the WAL.
    #[test]
    fn a_request_outside_the_wal_is_answered_not_available() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut peer = Listener::new(&hub, 1);
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: vec![Peer(0), Peer(1)],
        };
        // A group of two: the primary's own durable write is a quorum.
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        let (header, body) = request(b"x");
        let ops = SLOTS + 100;
        while r.op() < ops {
            if r.queued() == 0 {
                r.request(&mut io, &header, &body).unwrap();
            }
            drain(&mut io, &mut r);
            peer.pump(&pool);
        }
        drain(&mut io, &mut r);
        assert_eq!((r.commit_min(), r.wal_first()), (ops, 101));
        let c = r.prepare_header(150).unwrap().checksum.get();
        peer.got.clear();
        for (command, op, body) in [
            (Command::RequestPrepare, 5, 7u128.to_le_bytes().to_vec()),
            (Command::RequestHeaders, 100, 90u64.to_le_bytes().to_vec()),
            (Command::RequestPrepare, 150, c.to_le_bytes().to_vec()),
        ] {
            r.receive(&mut io, &sent(1, command, 0, op, 0, &body));
            drain(&mut io, &mut r);
            peer.pump(&pool);
        }
        assert_eq!(
            peer.of(Command::Headers),
            [(5, Vec::new()), (100, Vec::new())]
        );
        let prepares = peer.of(Command::Prepare);
        assert_eq!(prepares.len(), 1);
        assert_eq!((prepares[0].0, &prepares[0].1[..]), (150, &b"x"[..]));
    }

    /// A replica whose log starts at a checkpoint answers request_headers
    /// for ops before it with the headers its WAL still holds, chained back
    /// from the checkpoint's header; when they do not chain to it, "not
    /// available".
    #[test]
    fn headers_before_the_log_are_served_from_the_wal_only_when_they_chain() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut peer = Listener::new(&hub, 1);
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: vec![Peer(0), Peer(1)],
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        let (header, body) = request(b"x");
        while r.op() < 120 {
            if r.queued() == 0 {
                r.request(&mut io, &header, &body).unwrap();
            }
            drain(&mut io, &mut r);
            peer.pump(&pool);
        }
        drain(&mut io, &mut r);
        let before: Vec<u8> = (91..=99)
            .flat_map(|op| r.prepare_header(op).unwrap().as_bytes().to_vec())
            .collect();
        // The log starts at op 100 as if restarted from a checkpoint there.
        (r.log_start, r.start_header) = (100, r.prepare_header(100));
        assert_eq!(r.prepare_header(99), None, "before the log");
        let ask = sent(1, Command::RequestHeaders, 0, 99, 0, &91u64.to_le_bytes());
        peer.got.clear();
        r.receive(&mut io, &ask);
        drain(&mut io, &mut r);
        peer.pump(&pool);
        let served = peer.of(Command::Headers) == [(99, before)];
        assert!(served, "the headers of ops 91 to 99, from the WAL");
        // A start header whose parent no header of the WAL has.
        let mut start = r.start_header.unwrap();
        start.parent = 7.into();
        r.start_header = Some(start);
        peer.got.clear();
        r.receive(&mut io, &ask);
        drain(&mut io, &mut r);
        peer.pump(&pool);
        let unavailable = peer.of(Command::Headers) == [(99, Vec::new())];
        assert!(unavailable, "not available: no header chains to the start");
    }

    /// A header of the WAL stands in for one of the log only before the
    /// log's start: an op after it that the log lacks stops the replica,
    /// though the WAL holds a header for it.
    #[test]
    #[should_panic(expected = "the log's headers are held")]
    fn a_gap_in_the_log_after_its_start_stops_the_replica() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut peer = Listener::new(&hub, 1);
        let mut io = Memory::new(&hub, Peer(0), zones(), 64, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: vec![Peer(0), Peer(1)],
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        let (header, body) = request(b"x");
        while r.op() < 120 {
            if r.queued() == 0 {
                r.request(&mut io, &header, &body).unwrap();
            }
            drain(&mut io, &mut r);
            peer.pump(&pool);
        }
        drain(&mut io, &mut r);
        // The log ends at op 110 with no headers after it; the WAL holds 115.
        (r.op, r.log_headers) = (110, Default::default());
        assert!(r.wal.header_of(115).is_some());
        let mut header = r.header(Command::StartView);
        r.headers_message(&mut header, &[], 111..=115);
    }

    /// Replica 2 of 3, a backup of view 0 with an empty log, once a commit
    /// from its primary showed that it lags more than a WAL holds: it asks
    /// every peer for its latest checkpoint.
    fn lagging<'a>(io: &mut Memory, pool: &'a MessagePool) -> Replica<'a, Noop> {
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 2,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(io, config, Noop, pool);
        drain(io, &mut r);
        r.receive(io, &sent(0, Command::Commit, 0, 0, SLOTS + 10, &[]));
        drain(io, &mut r);
        assert!(matches!(r.sync, Some(Sync::Asking)));
        assert_eq!(r.need(), Some(Need::SyncCheckpoint));
        r
    }

    /// A backup at op 0 learns from a prepare of its view's primary that the
    /// primary's head is past a WAL's worth of ops after its log, while the
    /// commit is not: the op after its log is outside the primary's WAL, and
    /// it asks for a checkpoint. A head one WAL ahead is still in reach.
    #[test]
    fn a_backup_whose_primary_heads_past_its_wal_asks_for_a_checkpoint() {
        let (hub, pool) = (Hub::new(), MessagePool::new(16));
        for (head, asks) in [(SLOTS, false), (SLOTS + 1, true)] {
            let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
            let config = Config {
                cluster: CLUSTER,
                group: GROUP,
                replica: 2,
                peers: (0..3).map(Peer).collect(),
            };
            let mut r = Replica::new(&mut io, config, Noop, &pool);
            drain(&mut io, &mut r);
            r.receive(&mut io, &prepare(head, 7, &[]));
            drain(&mut io, &mut r);
            assert_eq!(r.commit_max, 0, "the commit is below the head");
            assert_eq!(matches!(r.sync, Some(Sync::Asking)), asks, "head {head}");
        }
    }

    /// A sync_checkpoint from `from` naming the checkpoint whose op's
    /// prepare is `checkpoint`.
    fn sync_checkpoint(from: u8, checkpoint: &[u8]) -> Vec<u8> {
        let mut body = checkpoint[..HEADER].to_vec();
        body.resize(SYNC_BODY, 0);
        let op = Header::decode(checkpoint).unwrap().op.get();
        sent(from, Command::SyncCheckpoint, 0, op, 0, &body)
    }

    /// While a lagging replica makes the checkpoint a quorum named durable,
    /// it starts no WAL write: not a peer's copy of a prepare whose slot is
    /// damaged, nor a prepare it holds that the WAL has not taken yet. The
    /// adoption then moves the WAL's head, which needs nothing in flight.
    #[test]
    fn a_replica_adopting_a_checkpoint_starts_no_wal_write() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 2,
            peers: (0..3).map(Peer).collect(),
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        drain(&mut io, &mut r);
        let mut checksums = vec![checksum(&CLUSTER.to_le_bytes())];
        let mut prepares = Vec::new();
        for op in 1..=3 {
            let p = prepare(op, checksums[op as usize - 1], &[op as u8]);
            checksums.push(Header::decode(&p).unwrap().checksum.get());
            r.receive(&mut io, &p);
            drain(&mut io, &mut r);
            prepares.push(p);
        }
        r.set_faulty(2, true);
        r.receive(&mut io, &sent(0, Command::Commit, 0, 0, SLOTS + 10, &[]));
        drain(&mut io, &mut r);
        // Op 3 is held, and not yet in the WAL.
        r.wal.rewind(2, checksums[2]);
        r.appended = 2;
        let checkpoint = prepare(CHECKPOINT_INTERVAL, 5, b"c");
        for from in [0, 1] {
            r.receive(&mut io, &sync_checkpoint(from, &checkpoint));
        }
        assert!(r.persisting && matches!(r.sync, Some(Sync::Adopting(_))));
        r.receive(&mut io, &prepares[1]);
        r.append(&mut io);
        assert!(r.wal.idle(), "no write of op 2 or op 3 is in flight");
        drain(&mut io, &mut r);
        assert_eq!(
            (r.checkpoint_op(), r.syncs()),
            (CHECKPOINT_INTERVAL, (1, 1))
        );
    }

    /// A lagging replica that becomes the new primary of a view change while
    /// it asks for a checkpoint adopts none, even one both peers name: the
    /// view change gives way. As a backup of the next view, it adopts it.
    #[test]
    fn a_lagging_new_primary_adopts_no_checkpoint_until_it_is_a_backup() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = lagging(&mut io, &pool);
        let votes = |r: &mut Replica<'_, Noop>, io: &mut Memory, view: u32| {
            for from in [0, 1] {
                r.receive(io, &sent(from, Command::StartViewChange, view, 0, 0, &[]));
                drain(io, r);
            }
            assert_eq!((r.view(), r.status()), (view, Status::ViewChange));
        };
        votes(&mut r, &mut io, 2);
        assert_eq!(r.primary(), 2, "the new primary of view 2");
        let checkpoint = prepare(CHECKPOINT_INTERVAL, 5, b"c");
        for from in [0, 1] {
            r.receive(&mut io, &sync_checkpoint(from, &checkpoint));
            drain(&mut io, &mut r);
        }
        assert!(matches!(r.sync, Some(Sync::Asking)), "it goes on asking");
        assert_eq!((r.checkpoint_op(), r.syncs()), (0, (0, 0)));
        votes(&mut r, &mut io, 3);
        assert_eq!(r.primary(), 0, "a backup of view 3");
        r.receive(&mut io, &sync_checkpoint(0, &checkpoint));
        drain(&mut io, &mut r);
        assert_eq!(
            (r.checkpoint_op(), r.syncs()),
            (CHECKPOINT_INTERVAL, (1, 1))
        );
    }

    /// A lagging backup of 3 takes a checkpoint only once both other
    /// replicas name it: one peer naming another one, and one peer naming
    /// it twice, are not enough. It then goes on from the checkpoint op.
    #[test]
    fn a_lagging_backup_adopts_only_a_checkpoint_a_replication_quorum_names() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = lagging(&mut io, &pool);
        let checkpoint = prepare(CHECKPOINT_INTERVAL, 5, b"c");
        let lie = prepare(2 * CHECKPOINT_INTERVAL, 5, b"l");
        for message in [
            sync_checkpoint(0, &checkpoint),
            sync_checkpoint(1, &lie),
            sync_checkpoint(0, &checkpoint),
        ] {
            r.receive(&mut io, &message);
            drain(&mut io, &mut r);
            assert!(matches!(r.sync, Some(Sync::Asking)));
        }
        assert_eq!(r.checkpoint_op(), 0);
        r.receive(&mut io, &sync_checkpoint(1, &checkpoint));
        drain(&mut io, &mut r);
        let c = *Header::decode(&checkpoint).unwrap();
        assert!(!r.syncing(), "a state with no blocks is loaded at once");
        assert_eq!(r.syncs(), (1, 1));
        let op = CHECKPOINT_INTERVAL;
        assert_eq!((r.checkpoint_op(), r.op(), r.commit_min()), (op, op, op));
        assert_eq!(
            (r.prepare_header(op), r.prepare_header(op - 1)),
            (Some(c), None)
        );
        let vsr = &r.superblock.record().unwrap().vsr;
        assert_eq!(
            vsr.checkpoint_header.as_ref(),
            Some(&checkpoint[..HEADER].try_into().unwrap())
        );
        r.receive(&mut io, &prepare(op + 1, c.checksum.get(), b"n"));
        drain(&mut io, &mut r);
        assert_eq!((r.op(), r.durable), (op + 1, op + 1));
    }

    /// The assertion behind the test above.
    #[test]
    #[should_panic(
        expected = "a checkpoint that a replication quorum of peers did not name is never adopted"
    )]
    fn a_checkpoint_one_peer_names_is_never_adopted() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = lagging(&mut io, &pool);
        let target = Target {
            header: *Header::decode(&prepare(CHECKPOINT_INTERVAL, 5, b"c")).unwrap(),
            roots: superblock::Checkpoint::default(),
        };
        r.answers[0] = Some(target);
        r.sync = Some(Sync::Adopting(0b01));
        r.adopt_checkpoint(&mut io);
    }

    /// A syncing replica serves no read, and acknowledges no prepare up to
    /// the checkpoint it adopted (an assertion).
    #[test]
    fn a_syncing_replica_refuses_reads() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = lagging(&mut io, &pool);
        let reference = Reference {
            address: 1,
            checksum: 2,
        };
        let kind = granite_storage::grid::BlockType::PartData;
        assert_eq!(r.read_block(&mut io, reference, kind), Err(Busy));
    }

    #[test]
    #[should_panic(expected = "at or before the checkpoint the log starts from")]
    fn a_synced_replica_that_acknowledges_the_checkpoint_op_stops() {
        let (hub, pool) = (Hub::new(), MessagePool::new(32));
        let mut io = Memory::new(&hub, Peer(2), zones(), 64, 2);
        let mut r = lagging(&mut io, &pool);
        let checkpoint = prepare(CHECKPOINT_INTERVAL, 5, b"c");
        for from in [0, 1] {
            r.receive(&mut io, &sync_checkpoint(from, &checkpoint));
            drain(&mut io, &mut r);
        }
        assert_eq!(r.checkpoint_op(), CHECKPOINT_INTERVAL);
        r.acknowledge(&mut io, CHECKPOINT_INTERVAL);
    }

    /// The headers a do_view_change or start_view carries end at its op and
    /// number at most the last 64 of the log, fewer when the sender's log
    /// starts at a checkpoint, none only for an empty log.
    #[test]
    fn a_view_change_body_holds_the_last_headers_of_the_log() {
        let body = |count: usize| vec![0; count * HEADER];
        assert_eq!(super::sent(100, &body(64)), Some(37..=100));
        let c = CHECKPOINT_INTERVAL;
        assert_eq!(super::sent(c + 10, &body(11)), Some(c..=c + 10));
        assert_eq!(
            super::sent(100, &body(10)),
            None,
            "short, not from a checkpoint"
        );
        assert_eq!(super::sent(3, &body(3)), Some(1..=3));
        assert!(super::sent(0, &body(0)).is_some_and(|ops| ops.is_empty()));
        assert_eq!(super::sent(100, &body(65)), None);
        assert_eq!(super::sent(3, &body(4)), None);
        assert_eq!(super::sent(5, &body(0)), None);
    }

    fn replica<'a>(io: &mut Memory, pool: &'a MessagePool) -> Replica<'a, Noop> {
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: (0..3).map(Peer).collect(),
        };
        Replica::new(io, config, Noop, pool)
    }

    fn counts(r: &Replica<'_, Noop>) -> (Vec<u64>, Vec<u64>) {
        (
            commands().map(|c| r.received(c)).collect(),
            Dropped::ALL.iter().map(|&d| r.dropped(d)).collect(),
        )
    }

    #[test]
    fn messages_for_another_cluster_or_group_or_of_unknown_command_are_dropped_and_counted() {
        let (hub, pool) = (Hub::new(), MessagePool::new(4));
        let mut io = Memory::new(&hub, Peer(0), zones(), 8, 0);
        let mut r = replica(&mut io, &pool);
        let mut unknown = message(Command::Commit, CLUSTER, GROUP);
        unknown[offset_of!(Header, command)] = 0xEE;
        let sum = checksum(&unknown[offset_of!(Header, checksum_body)..]);
        unknown[..16].copy_from_slice(&sum.to_le_bytes());
        let mut corrupt = message(Command::Commit, CLUSTER, GROUP);
        corrupt[200] ^= 1;
        for (bytes, reason) in [
            (unknown, Dropped::UnknownCommand),
            (
                message(Command::Commit, CLUSTER + 1, GROUP),
                Dropped::WrongCluster,
            ),
            (
                message(Command::Commit, CLUSTER, GROUP + 1),
                Dropped::WrongGroup,
            ),
            (corrupt, Dropped::Invalid),
            (vec![0; 10], Dropped::Invalid),
            (
                message(Command::Reply, CLUSTER, GROUP),
                Dropped::NotForReplica,
            ),
        ] {
            let (received, mut dropped) = counts(&r);
            r.receive(&mut io, &bytes);
            dropped[reason as usize] += 1;
            assert_eq!(counts(&r), (received, dropped), "{reason:?}");
        }
        // Re-sealed with a replica index outside the group of three.
        let mut header = *Header::decode(&message(Command::Commit, CLUSTER, GROUP)).unwrap();
        header.replica = 3;
        header.seal(&[]);
        r.receive(&mut io, header.as_bytes());
        assert_eq!(r.dropped(Dropped::Invalid), 3);
        assert_eq!(r.received(Command::Commit), 0);
    }

    #[test]
    fn every_command_is_dispatched_in_the_statuses_that_accept_it_and_dropped_in_the_others() {
        let (hub, pool) = (Hub::new(), MessagePool::new(4));
        let mut io = Memory::new(&hub, Peer(0), zones(), 8, 0);
        let mut r = replica(&mut io, &pool);
        for command in commands() {
            for status in ALL {
                r.status = status;
                let (mut received, mut dropped) = counts(&r);
                r.receive(&mut io, &message(command, CLUSTER, GROUP));
                match accepted(command) {
                    Ok(statuses) if statuses.contains(&status) => {
                        received[command as usize - 1] += 1;
                    }
                    Ok(_) => dropped[Dropped::WrongStatus as usize] += 1,
                    Err(reason) => dropped[reason as usize] += 1,
                }
                assert_eq!(counts(&r), (received, dropped), "{command:?} in {status:?}");
            }
            assert!(
                accepted(command).is_err() || r.received(command) > 0,
                "{command:?} has a dispatch entry"
            );
        }
    }

    #[test]
    fn accepted_connections_beyond_the_bound_are_closed() {
        let (hub, pool) = (Hub::new(), MessagePool::new(8));
        let mut io = Memory::new(&hub, Peer(0), [0; 4], 8, 0);
        let config = Config {
            cluster: CLUSTER,
            group: GROUP,
            replica: 0,
            peers: vec![Peer(0)],
        };
        let mut r = Replica::new(&mut io, config, Noop, &pool);
        let mut others: Vec<Memory> = (1..=3)
            .map(|i| Memory::new(&hub, Peer(i), [0; 4], 8, i))
            .collect();
        for other in &mut others {
            other.connect(0, Peer(0)).unwrap();
        }
        for _ in 0..10 {
            while let Some(completion) = io.poll() {
                r.complete(&mut io, completion);
            }
            others.iter_mut().for_each(|o| while o.poll().is_some() {});
        }
        assert_eq!(r.inbound.len(), INBOUND_PER_REPLICA);
        assert!(r.inbound.iter().all(|c| c.posted));
        assert!(
            r.accepting,
            "it still accepts, and closes what is over the bound"
        );
    }

    fn snake(name: &str) -> String {
        let mut out = String::new();
        for c in name.chars() {
            if c.is_uppercase() && !out.is_empty() {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        }
        out
    }

    /// The table of document 02 section 2 lists every message the replica
    /// dispatches, and its "Accepted in" column is `accepted`.
    #[test]
    fn document_02_lists_each_message_with_the_statuses_that_accept_it() {
        let doc = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../docs/02-replication.md"
        ))
        .unwrap();
        let section = doc.split("## 2. Messages").nth(1).unwrap();
        let section = section.split("\n## ").next().unwrap();
        let mut listed = Vec::new();
        for row in section.lines().filter(|l| l.starts_with("| ")).skip(1) {
            let cells: Vec<&str> = row.split('|').map(str::trim).collect();
            let statuses = match cells[3] {
                "all" => Ok(ALL.to_vec()),
                "none: clients receive it" => Err(Dropped::NotForReplica),
                list => Ok(list
                    .split(", ")
                    .map(|s| *ALL.iter().find(|a| snake(&format!("{a:?}")) == s).expect(s))
                    .collect()),
            };
            for name in cells[1].split(", ") {
                let command = commands()
                    .find(|c| snake(&format!("{c:?}")) == name)
                    .unwrap_or_else(|| panic!("{name} is a command"));
                assert_eq!(accepted(command).map(<[_]>::to_vec), statuses, "{name}");
                listed.push(command);
            }
        }
        // Document 04 section 4 adds the cross-shard messages.
        let rest: Vec<_> = commands().filter(|c| !listed.contains(c)).collect();
        assert_eq!(rest, [Command::Propose, Command::Vote]);
    }
}
