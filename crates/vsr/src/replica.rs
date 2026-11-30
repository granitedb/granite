//! The replica (document 02 sections 1 to 4): its state, the dispatch of
//! received messages by command with the statuses that accept each, its
//! timeouts, its connections to the other replicas, normal operation and
//! view change.
//!
//! A replica is a [`Tasks`] of the shard's event loop and reaches the
//! outside world only through the [`Io`] it is handed.
//!
//! Normal operation (section 3):
//! - The primary takes a request into a bounded queue, or refuses it with
//!   [`Busy`]. While fewer than `FORMAT.pipeline_depth` prepares are
//!   uncommitted, it turns the oldest queued request into the next prepare
//!   (op, timestamp, and the parent checksum that chains it to the previous
//!   one), and hands it to its WAL and to every backup at once.
//! - A backup accepts a prepare, in status normal, only if it is the next op
//!   and its parent is the checksum of the backup's last prepare, and it
//!   comes from the primary of its view or is the one the log installed with
//!   its view names. It writes it to its WAL and sends prepare_ok once the
//!   WAL reports it durable (invariant 6). A prepare beyond the next op, or
//!   one that does not extend the chain, is counted for repair (T2.2.4) and
//!   never written.
//! - The primary commits an op once a replication quorum, its own durable
//!   write included, holds it, in op order; it then executes it and replies
//!   to the client on the connection the request came on.
//! - A backup learns commit_max from each prepare and commit of the primary
//!   and executes, in op order, every committed op it holds.
//! - On its heartbeat the primary sends commit_max, and sends each
//!   uncommitted prepare again to every backup that has not acknowledged it
//!   and has nothing queued still on its way.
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
//!   op and every later one are truncated. Otherwise the view change waits:
//!   the prepare must come from repair (T2.2.4), and a prepare no one can
//!   provide, which may have committed, blocks the view change. The primary
//!   never installs a log whose prepares it does not hold. It makes the view,
//!   log_view and the installed log's headers durable together.
//! - StartView: once they are durable, it takes status normal, sends
//!   start_view with the headers of its last ops, and commits the kept
//!   suffix in its view from the prepare_oks of that view.
//! - ReceiveStartView: a replica adopts a start_view of a later view, or of
//!   its view while in view_change, if it can check its own log against the
//!   headers: it keeps its ops that agree and truncates the rest, makes the
//!   view, log_view and headers durable, then takes status normal and
//!   acknowledges every durable uncommitted op it holds. The primary
//!   re-replicates the rest on its heartbeat.
//! - ResendStartView: a replica that sees a prepare or commit of a later
//!   view, or of its view while still in view_change, asks that view's
//!   primary with request_start_view.
//!
//! The view and log_view of every message a replica sends are durable in
//! its superblock (an assertion in [`Replica::send`]). Ops the replica drops
//! from its log, or from the log it installs, are kept for the simulator's
//! checker; see [`Replica::truncated`].
//!
//! Connections: a replica connects to every other replica and sends only on
//! those connections, and receives only on the connections others open to
//! it, so it never has to learn who is at the other end of an accepted one.
//! It replies to a client on the accepted connection its request came on.

use std::collections::VecDeque;

use granite_base::checksum::checksum;
use granite_base::constants::{FORMAT, PROCESS_CONFIG_DEFAULT};
use granite_base::header::{Command, Error, Header, Operation, VERSION};
use granite_io::event_loop::{Class, Tasks};
use granite_io::message_pool::{Message, MessagePool};
use granite_io::{Completion, Connection, Full, Io, Peer, Tag};
use granite_storage::superblock::{Identity, Superblock};
use granite_storage::wal::{Event, Wal};
use zerocopy::{FromZeros, IntoBytes};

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
        // prepare of a normal view.
        C::Request
        | C::PrepareOk
        | C::RequestStartView
        | C::RequestSyncCheckpoint
        | C::SyncCheckpoint
        | C::Propose
        | C::Vote => &[Normal],
        // The new primary repairs its log during the view change; a replica
        // in a view change that sees a prepare or commit of its new view
        // asks for the start_view it missed.
        C::Prepare | C::Commit | C::RequestHeaders | C::Headers | C::RequestPrepare => {
            &[Normal, ViewChange]
        }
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

fn tag(kind: u64, arg: u64) -> Tag {
    assert!(arg < 1 << 48);
    kind << 48 | arg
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
    /// A reply is being sent on it.
    sending: bool,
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
    /// The header checksum of op `op`: the next prepare's parent.
    parent: u128,
    /// The timestamp of op `op`.
    timestamp: u64,
    /// The prepares from the oldest not yet both executed and appended to
    /// op `op`, in op order.
    pipeline: VecDeque<Entry>,
    /// At the primary: requests waiting for room in the pipeline, each with
    /// the connection it came on.
    requests: VecDeque<(Message, Option<Connection>)>,
    wal: Wal,
    state_machine: S,
    pool: &'a MessagePool,
    /// The primary's commit heartbeat.
    heartbeat: Timeout,
    /// A backup's silence from the primary.
    suspicion: Timeout,
    /// To each replica, by index; this replica's own entry stays unused.
    links: Vec<Link>,
    inbound: Vec<Inbound>,
    accepting: bool,
    received: [u64; COMMANDS],
    dropped: [u64; Dropped::ALL.len()],
    busy: u64,
    gaps: u64,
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
    log_headers: Vec<Header>,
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
    /// A start_view to adopt: its view and commit, and its headers.
    start_view: Option<(u32, u64)>,
    start_headers: Vec<Header>,
    /// The last ops dropped from the log, or from the log being installed,
    /// as (op, checksum), and how many were dropped in all.
    truncated: VecDeque<(u64, u128)>,
    truncations: u64,
    /// Views whose change waits for a prepare only repair can bring.
    repairs: u64,
    /// The view in which `repairs` last counted.
    blocked_view: Option<u32>,
    /// The view whose start_view this replica could not check its log
    /// against.
    unchecked_view: Option<u32>,
    /// The highest view, and log_view, a sent message stands on.
    sent_view: u32,
    sent_log_view: u32,
}

impl<'a, S: StateMachine> Replica<'a, S> {
    /// A replica of a new group, on a data file just formatted, in status
    /// normal at view zero with an empty log, with buffers from `pool`. It
    /// starts connecting to its peers at once.
    pub fn new<I: Io>(io: &mut I, config: Config, state_machine: S, pool: &'a MessagePool) -> Self {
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
        let superblock = Superblock::formatted(
            identity,
            tag(T_SUPERBLOCK, 0),
            pool.acquire().expect("a buffer for the superblock"),
        );
        let mut this = Replica {
            status: Status::Normal,
            view: 0,
            log_view: 0,
            op: 0,
            commit_min: 0,
            commit_max: 0,
            appended: 0,
            durable: 0,
            acknowledged: 0,
            parent: root,
            timestamp: 0,
            pipeline: VecDeque::with_capacity(PIPELINE),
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
            replies: 0,
            root,
            superblock,
            persisting: false,
            log_headers: Vec::with_capacity(VIEW_HEADERS),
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
            start_headers: Vec::with_capacity(VIEW_HEADERS),
            truncated: VecDeque::with_capacity(TRUNCATED_KEPT),
            truncations: 0,
            repairs: 0,
            blocked_view: None,
            unchecked_view: None,
            sent_view: 0,
            sent_log_view: 0,
            config,
        };
        this.arm(io.monotonic());
        this.connect(io);
        this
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

    /// Replies made by the primary, sent or not.
    pub fn replies(&self) -> u64 {
        self.replies
    }

    /// The header of op `op` of the log, if this replica holds its prepare
    /// and the header is still in memory or in the WAL.
    pub fn prepare_header(&self, op: u64) -> Option<Header> {
        if op == 0 || op > self.op {
            return None;
        }
        if let Some(i) = self.index(op) {
            return Some(*Header::decode(self.pipeline[i].message.bytes()).expect("sealed"));
        }
        self.wal.header_of(op).copied()
    }

    /// The last ops this replica dropped from its log, or from the log it
    /// installed as a new primary, as (op, checksum), oldest first: the
    /// last [`TRUNCATED_KEPT`] of [`Replica::truncations`].
    pub fn truncated(&self) -> &VecDeque<(u64, u128)> {
        &self.truncated
    }

    /// Ops dropped in all.
    pub fn truncations(&self) -> u64 {
        self.truncations
    }

    /// Views whose change waited for a prepare only repair (T2.2.4) can
    /// bring, or in which a start_view could not be checked against the log.
    pub fn repairs(&self) -> u64 {
        self.repairs
    }

    /// Whether this replica waits, in a view change, for repair (T2.2.4)
    /// because its log lags too far behind the start_view of its view to be
    /// checked against its headers.
    pub fn needs_repair(&self) -> bool {
        self.status != Status::Normal && self.unchecked_view == Some(self.view)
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
            .last()
            .map_or(self.op, |h| h.op.get().max(self.op))
    }

    /// The header of op `op` of the log, prepare held or not.
    fn log_header(&self, op: u64) -> Option<Header> {
        if op <= self.op {
            return self.prepare_header(op);
        }
        let first = self.log_headers.first()?.op.get();
        self.log_headers
            .get(usize::try_from(op.checked_sub(first)?).ok()?)
            .copied()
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
        match self.check(bytes) {
            Ok(header) => self.dispatch(io, &header, &bytes[HEADER..], from),
            Err(reason) => self.dropped[reason as usize] += 1,
        }
    }

    fn check(&self, bytes: &[u8]) -> Result<Header, Dropped> {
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
            // A backup refuses nothing: the client learns the primary with
            // sessions (T2.2.9). A busy primary's refusal is counted.
            C::Request => {
                if self.is_primary() {
                    let _ = self.queue(io, header, body, from);
                }
            }
            C::Prepare => {
                self.heard(io, header);
                self.on_prepare(io, header, body);
            }
            C::Commit => {
                self.heard(io, header);
                if self.is_from_primary(header) {
                    self.commit_max = self.commit_max.max(header.commit.get());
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
                    self.send_start_view(io, Some(header.replica));
                }
            }
            // Repair (T2.2.4). A view change carries its nacks in
            // do_view_change (open point O4 of document 02a); nack_prepare
            // is left to repair.
            C::RequestHeaders | C::Headers | C::RequestPrepare | C::NackPrepare => {}
            // Grid repair and state sync.
            C::RequestBlock | C::Block | C::RequestSyncCheckpoint | C::SyncCheckpoint => {}
            // Liveness and clock samples.
            C::Ping | C::Pong => {}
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
        while self.is_primary() && self.pipeline.len() < PIPELINE {
            let Some((mut message, client)) = self.requests.pop_front() else {
                break;
            };
            let request = *Header::decode(message.bytes()).expect("a checked request");
            let size = request.size.get() as usize;
            let mut header = self.header(Command::Prepare);
            header.parent = self.parent.into();
            header.client = request.client;
            header.request = request.request;
            header.operation = request.operation;
            header.op = (self.op + 1).into();
            header.commit = self.commit_max.into();
            // shortcut: the wall clock, kept strictly increasing; T2.2.8
            // synchronises it and adds the previous batch's size.
            let now = u64::try_from(io.realtime()).unwrap_or(0);
            self.timestamp = now.max(self.timestamp + 1);
            header.timestamp = self.timestamp.into();
            let bytes = message.bytes_mut().expect("only handle");
            header.seal(&bytes[HEADER..size]);
            bytes[..HEADER].copy_from_slice(header.as_bytes());
            bytes[size..size.next_multiple_of(SECTOR)].fill(0);
            assert!(self.commit_max + (PIPELINE as u64) > self.op);
            self.push(&header, message.clone(), client);
            self.broadcast(io, &message);
        }
        self.append(io);
    }

    /// Adds the prepare in `message`, whose header is `header`, to the log.
    fn push(&mut self, header: &Header, message: Message, client: Option<Connection>) {
        let op = header.op.get();
        assert_eq!(op, self.op + 1, "prepares extend the log in op order");
        assert_eq!(header.parent.get(), self.parent, "and its hash chain");
        assert!(self.pipeline.len() < PIPELINE);
        self.op = op;
        self.parent = header.checksum.get();
        self.timestamp = header.timestamp.get();
        self.pipeline.push_back(Entry {
            op,
            message,
            acks: 0,
            client,
        });
    }

    /// At a backup in status normal: accepts the next prepare, from the
    /// primary of its view or named by the log installed with its view,
    /// writes it and acknowledges it once durable; learns commit_max from
    /// the primary of its view.
    fn on_prepare<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let current = self.is_from_primary(header);
        if !current {
            self.behind(io, header);
        }
        if self.status != Status::Normal || self.is_primary() {
            return;
        }
        if current {
            self.commit_max = self.commit_max.max(header.commit.get());
            // Executing first makes room for this prepare.
            self.execute(io);
        }
        let op = header.op.get();
        let checksum = header.checksum.get();
        // The new primary sends again, unchanged, the prepares of earlier
        // views that its log kept.
        let named = self
            .log_header(op)
            .is_some_and(|h| op > self.op && h.checksum.get() == checksum);
        if op <= self.op {
            // A resend or a duplicate: acknowledge again what is durable.
            // This log is a prefix of the primary's, so whoever sent it, a
            // prepare this replica holds is the primary's at that op.
            if self.checksum_at(op) == Some(checksum) && op <= self.durable {
                self.acknowledge(io, op);
            }
        } else if !current && !named {
            // Not of this view's log.
        } else if op > self.op + 1 || header.parent.get() != self.parent {
            // shortcut: counted only; repair (T2.2.4) fetches what is missing.
            self.gaps += 1;
        } else if self.pipeline.len() < PIPELINE
            && let Some(mut message) = self.pool.acquire()
        {
            let size = header.size.get() as usize;
            let bytes = message.bytes_mut().expect("only handle");
            bytes[..HEADER].copy_from_slice(header.as_bytes());
            bytes[HEADER..size].copy_from_slice(body);
            bytes[size..size.next_multiple_of(SECTOR)].fill(0);
            self.push(header, message, None);
            self.append(io);
        }
        // Otherwise there is no room: the primary sends it again.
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
    /// it takes them.
    fn append<I: Io>(&mut self, io: &mut I) {
        while self.appended < self.op {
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
        while self.commit_min < self.commit_max.min(self.op) {
            let op = self.commit_min + 1;
            let Some(mut reply) = self.pool.acquire() else {
                return; // Retried on the next tick.
            };
            let entry = &self.pipeline[self.index(op).expect("held until executed")];
            assert_eq!(entry.op, op, "ops are executed once each, in op order");
            let primary = self.is_primary();
            // The primary never executes, and so never replies, before a
            // replication quorum holds the op, in its view or an earlier one.
            assert!(
                !primary || op <= self.view_commit || self.replicated(entry),
                "op {op} is not replicated"
            );
            let (message, client) = (entry.message.clone(), entry.client);
            let header = *Header::decode(message.bytes()).expect("sealed");
            let body = &message.bytes()[HEADER..header.size.get() as usize];
            let len = self.state_machine.execute(
                op,
                header.timestamp.get(),
                header.operation().expect("checked"),
                body,
                &mut reply.bytes_mut().expect("only handle")[HEADER..],
            );
            self.commit_min = op;
            if primary {
                self.reply(io, &header, reply, len, client);
            }
        }
        while let Some(entry) = self.pipeline.front()
            && entry.op <= self.commit_min.min(self.appended)
        {
            self.pipeline.pop_front();
        }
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

    fn on_heartbeat<I: Io>(&mut self, io: &mut I, now: u64) {
        assert!(self.is_primary());
        let mut header = self.header(Command::Commit);
        header.commit = self.commit_max.into();
        if let Some(message) = self.message(&mut header) {
            self.broadcast(io, &message);
        }
        // Prepares lost on the way, or refused for lack of room, go again,
        // to each backup that has nothing queued still on its way.
        for i in 0..self.pipeline.len() {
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

    /// A backup heard nothing from its primary, or a view change did not
    /// complete: it votes for the next view, or the latest one voted for.
    fn on_suspicion<I: Io>(&mut self, io: &mut I) {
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
        for h in &self.log_headers {
            record
                .vsr
                .headers
                .push(h.as_bytes().try_into().expect("a header"));
        }
        self.superblock.update(io, record);
        self.persisting = true;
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
        let mut header = self.header(Command::DoViewChange);
        header.op = self.log_op().into();
        header.commit = self.commit_max.into();
        // No slot is known faulty before repair and recovery read the WAL
        // (T2.2.4, T2.2.5): every prepare this replica wrote it holds.
        let faulty = 0;
        let prefix = [u64::from(self.log_view), self.durable, faulty];
        let Some(message) = self.headers_message(&mut header, &prefix) else {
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
    /// and then the headers of the last [`VIEW_HEADERS`] ops of the log, up
    /// to `header.op`; `header` is sealed. `None` without a free buffer.
    fn headers_message(&self, header: &mut Header, prefix: &[u64]) -> Option<Message> {
        let mut message = self.pool.acquire()?;
        let bytes = message.bytes_mut().expect("only handle");
        let mut at = HEADER;
        for word in prefix {
            bytes[at..at + 8].copy_from_slice(&word.to_le_bytes());
            at += 8;
        }
        let op = header.op.get();
        for k in window(op) {
            let h = self.log_header(k).expect("the log's last headers are held");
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
            && parse_headers(&body[DVC_PREFIX..], op, &mut dvc.headers);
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
    /// ops of its own that agree with it, and truncates what follows them
    /// only on a nack quorum for the first op it lacks.
    fn install<I: Io>(&mut self, io: &mut I) {
        if self.log_view == self.view || !self.dvcs[usize::from(self.config.replica)].present {
            return;
        }
        let present = || self.dvcs.iter().filter(|d| d.present);
        if present().count() < self.view_quorum() as usize {
            return;
        }
        let best = present()
            .max_by_key(|d| (d.log_view, d.op))
            .expect("a quorum is not empty");
        let commit = present()
            .map(|d| d.commit)
            .max()
            .expect("a quorum is not empty")
            .max(self.commit_max);
        let Some(agree) = self.agree(&best.headers) else {
            return self.blocked();
        };
        let end = best.op;
        // Ops of the log after `agree` that this replica would truncate.
        let mut cut = None;
        if agree < end {
            // Before the headers, ops this replica lacks, and may be
            // committed, are only for repair.
            let Some(next) = best.header(agree + 1) else {
                return self.blocked();
            };
            let checksum = next.checksum.get();
            let nacks = present().filter(|d| d.nacks(agree + 1, checksum)).count();
            // A committed op has no nack quorum; never truncate one.
            if nacks < self.nack_quorum() as usize || agree < commit {
                return self.blocked();
            }
            cut = Some(agree + 1);
        }
        if !self.truncate_ready(agree) {
            return; // The WAL finishes its appends first.
        }
        let kept: Vec<Header> = best
            .headers
            .iter()
            .filter(|h| h.op.get() <= agree)
            .copied()
            .collect();
        let dropped: Vec<(u64, u128)> = match cut {
            Some(from) => best
                .headers
                .iter()
                .filter(|h| h.op.get() >= from)
                .map(|h| (h.op.get(), h.checksum.get()))
                .collect(),
            None => Vec::new(),
        };
        for (op, checksum) in dropped {
            self.record_truncated(op, checksum);
        }
        self.truncate(agree);
        self.log_headers.clear();
        self.log_headers.extend_from_slice(&kept);
        self.log_view = self.view;
        self.commit_max = commit;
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
            assert_eq!(self.commit_min, 0, "an executed op is in every later log");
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
                if op > self.op || self.checksum_at(op) != Some(h.checksum.get()) {
                    break;
                }
                agree = op;
            }
        }
        assert!(
            agree >= self.commit_min,
            "an executed op is in every later view's log"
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
    /// flight.
    fn truncate_ready(&self, op: u64) -> bool {
        op >= self.appended || self.durable == self.appended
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
    }

    fn record_truncated(&mut self, op: u64, checksum: u128) {
        if self.truncated.len() == TRUNCATED_KEPT {
            self.truncated.pop_front();
        }
        self.truncated.push_back((op, checksum));
        self.truncations += 1;
    }

    /// A start_view of a later view, or of this view while its change is
    /// in progress, from that view's primary: adopted once this replica's
    /// view and the WAL allow (`ReceiveStartView` in the model).
    fn on_start_view<I: Io>(&mut self, io: &mut I, header: &Header, body: &[u8]) {
        let view = header.view.get();
        let primary = self.primary_of(view);
        if view < self.view || header.replica != primary || primary == self.config.replica {
            return;
        }
        if view == self.view && (self.status == Status::Normal || self.log_view == view) {
            return;
        }
        let (op, commit) = (header.op.get(), header.commit.get());
        if commit > op || !parse_headers(body, op, &mut self.start_headers) {
            self.dropped[Dropped::Invalid as usize] += 1;
            return;
        }
        if view > self.view {
            self.join(io, view);
        }
        self.start_view = Some((view, commit));
        self.advance(io);
    }

    /// Adopts the start_view held: keeps the ops of the log that agree with
    /// its headers and truncates the rest, then makes the view, log_view
    /// and headers durable. A log it cannot be checked against waits for
    /// repair (T2.2.4).
    fn adopt<I: Io>(&mut self, io: &mut I) {
        let Some((view, commit)) = self.start_view else {
            return;
        };
        if view != self.view || self.log_view == view {
            self.start_view = None;
            return;
        }
        let Some(agree) = self.agree(&self.start_headers) else {
            self.start_view = None;
            self.unchecked_view = Some(view);
            return self.blocked();
        };
        if !self.truncate_ready(agree) {
            return; // The WAL finishes its appends first.
        }
        self.truncate(agree);
        self.log_headers.clear();
        self.log_headers.extend_from_slice(&self.start_headers);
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
    /// replica `to`, or to every other replica.
    fn send_start_view<I: Io>(&mut self, io: &mut I, to: Option<u8>) {
        let mut header = self.header(Command::StartView);
        header.op = self.op.into();
        header.commit = self.commit_max.into();
        let Some(message) = self.headers_message(&mut header, &[]) else {
            return; // A backup that misses it asks again.
        };
        match to {
            Some(to) => self.send(io, to, &message),
            None => self.broadcast(io, &message),
        }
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

/// Reads into `into` the headers of a do_view_change or start_view body:
/// the prepares of [`window`] of `op`, each chained to the one before.
/// Returns whether the body is that.
fn parse_headers(bytes: &[u8], op: u64, into: &mut Vec<Header>) -> bool {
    into.clear();
    let ops = window(op);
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
                    self.advance(io);
                }
                self.wal.pump(io);
            }
            Completion::Read { .. } | Completion::Write { .. } | Completion::Fsync { .. } => {
                let mut last = None;
                self.wal.complete(io, completion, |event| match event {
                    Event::Appended { op } => last = Some(op),
                    Event::Read { .. } => unreachable!("the replica reads nothing back yet"),
                });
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
        self.connect(io);
        for r in 0..self.replica_count() {
            self.flush(io, r);
        }
        // Retry what a full backend or pool refused.
        self.wal.pump(io);
        self.superblock.resume(io);
        self.append(io);
        self.execute(io);
        self.advance(io);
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
    }

    fn run(&mut self, _io: &mut I, _class: Class) -> bool {
        false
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
        // Backups 1 and 2 never answer, so nothing commits.
        let mut r = replica(&mut io, &pool);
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
        assert_eq!(r.truncated().iter().copied().collect::<Vec<_>>(), [(1, c)]);
        let vsr = &r.superblock.record().unwrap().vsr;
        assert_eq!((vsr.view, vsr.log_view), (1, 1));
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
