# 02. Replication (VSR)

Each group is an independent Viewstamped Replication cluster of RF replicas (3 or 5, optionally 6 with flexible quorums), plus optional standbys. This document covers one group. Multi-group concerns are in document 04.

Basis: Liskov and Cowling, "Viewstamped Replication Revisited" (2012), with the changes TigerBeetle made for storage faults. Every rule here has been checked against the paper, against Alagappan et al., "Protocol-Aware Recovery for Consensus-Based Storage" (FAST 2018), and against TigerBeetle's published protocol description; the source of each rule, every deviation and every source rule we do not adopt are in [02a-replication-sources.md](02a-replication-sources.md).

## 0. Deployment assumptions (confirmed 2026-11-17)

| Assumption | Value | Consequence |
|---|---|---|
| Hardware | Bare metal, enterprise NVMe with power-loss protection | A durable write is expected in well under a millisecond; drives without power-loss protection are unsupported for production |
| Geography | One data center | Sub-millisecond network round trips; clocks disciplined by PTP or chrony to well under a millisecond |
| Clients | Hundreds to thousands of processes per cluster | Large session tables, server-side request coalescing |
| Failover | A group accepts writes again within 200 ms of primary failure | Tight timeouts, and a hard bound on event-loop stalls |

### Timing budget for 200 ms failover

| Step | Budget |
|---|---|
| Heartbeat interval (commit message when idle) | 10 ms |
| Suspicion timeout on a backup (no message from primary) | 60 ms, plus per-replica jitter up to 20 ms |
| start_view_change quorum, do_view_change, start_view | 3 network round trips plus one durable write each: under 10 ms |
| Repair of the uncommitted pipeline suffix | under 20 ms |
| Client discovers the new primary | client retry timeout 50 ms, then broadcast to all replicas; replicas also push a view hint |

What makes this safe rather than twitchy:
- **Quorum-gated suspicion.** A backup that times out sends start_view_change as a vote but stays in the current view. A replica changes status only after a view-change quorum of votes for the same view. One slow or partitioned backup cannot depose a healthy primary. (This differs from the letter of VR Revisited, section 4.2, and matches TigerBeetle's start-view-change protocol; include it in the model-checked specification.)
- **Event-loop stall bound.** No task on a shard thread may run longer than 1 ms without yielding; the loop's p99.9 iteration time must stay under 5 ms. Compaction, scans, bulk ingest and checkpoint writes are all sliced to this budget. This is measured in production and asserted in benchmarks, because a stalled primary looks exactly like a dead one.
- **Correlated failover.** A node failure triggers view changes in every group with a replica there, at once. The jitter is derived from (group, replica) so they do not synchronise.

## 1. Roles and state

- Primary of view v is replica `v mod replica_count`. No election, no randomness.
- Replica status: `normal`, `view_change`, `recovering`, `recovering_head` (WAL head is uncertain after a fault).
- Persistent state: superblock (view, log_view, the headers of the log installed with log_view, checkpoint), WAL, grid.
- Volatile state: op (highest prepared), commit_min (highest executed), commit_max (highest known committed), the pipeline of in-flight prepares.

Status transitions, as `granite_vsr::replica` implements them (section 4 for the view change, section 5 for recovery):

```text
  formatted data file                     restart, from any status
          |                                          |
          v                                          v
     +---------+  (2) votes, later view  +-------------+  (5)  +------------+
     | normal  | ----------------------> | view_change | <---- | recovering |
     |         | <---------------------- |             |       |            |
     +---------+  (3) log durable        +-------------+       +------------+
          ^                                     ^                 |      |
          |                                     | (7)         (6) |      |
          |                                     |                 v      |
          |                              +-----------------+             |
          |                              | recovering_head | <-----------+
          |                              +-----------------+
          +------------------------------ (4) -----------------------+
```

| Edge | When | Test |
|---|---|---|
| (1) new -> normal | A replica starts on a freshly formatted data file, in view 0. | `edge_new_to_normal` |
| (2) normal -> view_change | A view-change quorum of votes for a later view, or a do_view_change or start_view of one (section 4). | `edge_normal_to_view_change_and_back` |
| (3) view_change -> normal | The log it installed or adopted is durable with its view. | `edge_normal_to_view_change_and_back` |
| restart -> recovering | A crashed replica restarts: it opens the superblock and recovers the WAL, and handles no message until then. | `edge_restart_to_recovering` |
| (4) recovering -> normal | Its head is certain, it installed its view's log (log_view = view) and it is a backup of that view. | `edge_recovering_to_normal` |
| (5) recovering -> view_change | Its head is certain and it had joined a view whose log it had not installed; or it was the primary of its view, voted for the next one and joins it. | `edge_recovering_to_view_change` |
| (6) recovering -> recovering_head | Its head is uncertain. | `edge_recovering_to_recovering_head` |
| (7) recovering_head -> view_change | It adopts a start_view of its view or a later one; it takes status normal by edge 3 once the view is durable, at once if it already was. | `edge_recovering_head_to_view_change`, `recovering_head_adopts_a_start_view_and_takes_status_normal` |

The tests are in `crates/sim/tests/recovery.rs`, the last one in `granite_vsr::replica`. There is no other edge (`no_other_edge`): a replica reaches recovering and recovering_head only by a restart, and leaves recovering_head only for view_change. A replica that moves to a later view while in view_change, or votes while in recovering, keeps its status.

Quorums (flexible): replication quorum Qr and view-change quorum Qv with Qr + Qv > N, and Qv a majority (Qv > N / 2) so that any two view-change quorums intersect. The nack quorum, the number of replicas that must each prove they never acknowledged a prepare before it may be truncated (section 4), is Qn = N - Qr + 1: then the replicas that could have acknowledged it number at most Qr - 1, too few to have committed it.

| Replicas | Replication quorum | View-change quorum | Nack quorum |
|---|---|---|---|
| 3 | 2 | 2 | 2 |
| 5 | 3 | 3 | 3 |
| 6 | 3 | 4 | 4 |

## 2. Messages

All messages share a 256-byte header (document 05) and are checksummed.

| Message | Direction | Accepted in | Purpose |
|---|---|---|---|
| request | client -> primary | normal | A batch of events for one operation type |
| prepare | primary -> backups | normal, view_change, recovering | Header (op, view, commit, parent checksum, timestamp, client, request) plus body |
| prepare_ok | backup -> primary | normal | Durable acknowledgement of one prepare |
| commit | primary -> backups | normal, view_change, recovering | Heartbeat carrying commit_max; in view_change or recovering it shows a missed start_view |
| reply | primary -> client | none: clients receive it | Result of a request |
| start_view_change | any -> all | normal, view_change, recovering | Vote to leave the current view |
| do_view_change | any -> new primary | normal, view_change, recovering | Log suffix headers, log_view, op, commit, durable op, faulty slots: the new primary installs a log and counts nacks from it (section 4) |
| start_view | new primary -> all | all | Authoritative log suffix headers for the new view |
| request_start_view | replica -> primary | normal | Ask for start_view after falling behind |
| request_headers, headers | any | normal, view_change, recovering_head | Repair of the header chain (section 5). request_headers asks for the headers of ops `first` to `op`, its body `first` as a little-endian u64. headers answers with the consecutive headers it holds that end at `op`, at most 64, each chained to the one before, laid out as a start_view body. A headers message with no headers says that `op` is outside the sender's WAL ("not available"). A replica whose log starts at a checkpoint answers for ops up to that checkpoint too, with the headers its WAL's header ring still holds that chain back from the checkpoint's header: a peer short of the checkpoint repairs from them, and from the prepares request_prepare serves by checksum |
| request_prepare | any | normal, view_change, recovering_head | Repair of a missing or corrupt prepare by (op, checksum): `op`, and the checksum as a little-endian u128 body. The answer is the prepare message itself, unchanged, from whichever replica holds it; "not available" (an empty headers message for that op) if the op is outside the sender's WAL. A replica whose log starts at a checkpoint answers for an op up to that checkpoint too while its WAL still holds the prepare with that checksum: a peer short of the checkpoint may need it |
| nack_prepare | any | view_change | "I certainly never acknowledged this prepare": the sender has no prepare at that op and its slot is not faulty, holds a different prepare there, or holds this one but has not made it durable. A replica whose slot is corrupt never nacks, nor does one that restarted with an uncertain head for an op up to the op after its WAL's head that it has not written again since (it may have acknowledged it before the crash; a truncation lowers that bound). Lets a new primary truncate safely. `op`, and the checksum as a little-endian u128 body. In a view change the nacks of the do_view_change quorum are read from do_view_change (02a, O4); a replica in the view change also answers the new primary's request_prepare with nack_prepare, and the new primary counts those with them |
| request_block, block | any | all | Grid repair by (address, checksum) (section 5). request_block carries the address in `op`, the asking replica's last executed op in `commit`, and as its body the checksum as a little-endian u128 and then the block type as a byte. A replica that has executed fewer ops than `commit`, or has not yet written the block its state machine wrote last, answers only with the block, never "not available": it may still write the block; a syncing replica (section 5) answers either way, as it executes nothing until its sync ends, which may wait for that block. block answers with the same `op` and the block as its body, whole and checked against the reference by the sender's read; or, when the sender does not hold that block whole, with the checksum alone as its body ("not available") |
| ping, pong | any | all | Liveness and clock samples (section 6): ping carries the sender's monotonic clock in `op`; pong echoes it in `op` and carries the sender's wall clock in `timestamp`, in nanoseconds since the epoch. A pong with no body from a replica to a client is the view hint (section 4): a backup in status normal answers a request with it, and a replica that starts a view pushes it to every client that sent it a request. Its `view` is the sender's, and the primary is `view mod replica_count`. A client reads only `view`, never the clock fields, which are zero. A replica drops a pong, or anything but a request, on a connection that carried a request |
| request_sync_checkpoint | any | normal | State sync (section 5): asks every peer for its latest durable checkpoint. No body. A replica that is syncing itself does not answer |
| sync_checkpoint | any | normal, view_change, recovering_head | The sender's latest durable checkpoint: its op in `op`, and as its body the checkpoint op's prepare header, then the manifest, free set and client session table references, each an address as a little-endian u64 and a checksum as a little-endian u128 (328 bytes) |
| eviction | primary -> client | none: clients receive it | Session evicted |

A replica drops, and counts by reason, a message whose header or body does not check, whose command code is unknown, whose cluster id or group is not its own, whose sender index is not a replica of the group (requests excepted), or whose command its status does not accept (the "Accepted in" column; `granite_vsr::replica` holds the same rules, and a test compares the two). Every other message goes to its command's handler. The cross-shard propose and vote (document 04 section 4) are accepted in normal only.

## 3. Normal operation

1. Primary receives a request, checks the session (section 7), assigns `op = op + 1` and a timestamp (section 6), builds the prepare with `parent = checksum of prepare op-1`.
2. Primary writes the prepare to its WAL and sends it to backups concurrently. Replication is a ring by default (each replica forwards to the next) to save primary bandwidth, with direct fallback on timeout.
3. A backup accepts a prepare only if it is in the same view, status normal, and the prepare extends its hash chain. It writes to the WAL, then sends prepare_ok. Gaps trigger repair, not rejection.
4. On Qr prepare_oks (including its own durable write), the primary marks the op committed, executes it in order, replies to the client, and advances commit_max, which backups learn from the next prepare or commit heartbeat.
5. Backups execute ops in order up to commit_max once they hold the prepare.

Pipeline: up to 8 prepares in flight. Requests beyond that queue at the primary, in a bounded queue; a request that finds it full is refused with `busy`. Until client sessions (section 7) size the queue by the clients of a group and carry `busy` back to the client, the queue holds one pipeline's worth, and a refused request is only counted.

Details of the steps above, as `granite_vsr::replica` implements them:
- Op 0 is the root of the hash chain: the parent of op 1 is the checksum of the cluster id, the same on every replica.
- A prepare_ok names the prepare by (view, op): in one view only its primary prepares, and it assigns each op once.
- A backup sends prepare_ok for each op the WAL reports durable, and again when the primary resends a prepare it already holds durably. The primary counts its own durable write the same way, so it commits an op only once a replication quorum, itself included, holds it, and it commits in op order.
- On its heartbeat the primary sends commit_max to every backup, and sends each uncommitted prepare again to each backup that has not acknowledged it. A lost or refused prepare is therefore resent while it is uncommitted; once it is committed, the backup that lacks it needs repair (section 5).
- A backup learns commit_max from every prepare and commit of the primary of its view, gaps included, and executes every committed op it holds.
- A prepare is held in memory from the time it is prepared until it is both executed and handed to the WAL. Its op is at most 8 past the commit_max it carries, so a replica holds at most 8 prepares. A backup with no room drops the prepare, and the primary resends it.
- The timestamp is assigned as section 6 says. While the primary's clock is not synchronised, requests wait in its queue.

**Request coalescing (revised).** With thousands of clients each sending small batches, one prepare per request would cap throughput at prepares per second. So a prepare body is a sequence of request frames, each `(client, request number, operation, events)`. The primary fills the next prepare with every queued request that fits, from any client and any operation, in arrival order. The state machine executes frames in order and updates each client's session entry. Replies are split back per client. Batching in the client library still matters, but throughput no longer depends on it.

Execution is strictly sequential and deterministic. The state machine receives (op, timestamp, operation, body) and nothing else.

## 4. View change

Triggered when a backup hears nothing from the primary for a timeout (suspicion, step 1), or when a replica receives a do_view_change or start_view for a higher view, each of which implies a view-change quorum has already left the old view. A prepare or commit from a higher view, or from its own view while its view change is still in progress, makes the replica ask for that view with request_start_view. A start_view_change for the next view on its own moves no replica (quorum-gated suspicion, section 0). One for a view v two or more past the replica's own comes from a replica of view v - 1, since a replica votes for the view after its own and a voter follows a later vote (step 1): a view-change quorum joined v - 1, so the replica joins it too. Without this rule, a group whose new primary is down could wait forever. The replicas of the new view vote for the next one, while a primary of the old view still reaches some backups and keeps them from voting.

1. A backup that suspects the primary sends start_view_change for view + 1 to all replicas as a vote, and keeps its view and status: it still accepts the current view's prepares and commits. It repeats the vote while the suspicion lasts and stops when it hears from the primary again, which also drops the votes it heard. A replica in status view_change whose view change does not complete in time votes for the next view in the same way. A voter that sees a vote for a later view votes for that view instead, so that the voters meet on one view.
2. A replica that holds Qv start_view_change votes for the same view (its own included) increments its view, sets status view_change and stops accepting prepares from the old view. It makes view and log_view durable in the superblock, then sends do_view_change to the new primary, again on each heartbeat until the view starts, with its log_view, the head of its log, commit, its highest durable op, the headers of its last 64 ops (`granite_vsr::replica::VIEW_HEADERS`) and which of their slots are faulty (written but unreadable). The head and commit travel in the message header. The body is three little-endian u64 words: log_view, the highest durable op, and the faulty slots as a bitset whose bit i stands for the i-th header. Then come the headers of ops max(1, head - 63) to head, in op order, each chained to the one before, or of fewer, from the checkpoint op its log starts from after a restart or a state sync (section 5) when that is later. A replica always holds those headers: a backup takes a primary's whole window of them (which starts at the checkpoint op the primary's log starts from when that is later, and then the backup's window starts there too), and when a new primary drops its own headers from the first the selected log names otherwise (step 3) and that leaves a gap among its last 64, the selected log's headers past its prepares take their place. Dropping them instead would shorten the log it reports with its log_view if the view change moves on before the install ends, and a quorum could then select that shorter log over a committed op. The new primary records its own do_view_change once, as installing changes its log; the others send theirs again on each heartbeat. A start_view body (step 5) is the same headers with no words before them.
3. The new primary, on Qv do_view_change messages, its own among them, selects the log from the replica with the highest (log_view, op), installs those headers, and repairs any prepares it lacks. It keeps its own ops that agree with that log, checked through the hash chain from the first header, and drops the rest, which the selected log shows were never committed, with the headers it held past them and any from the first the selected log names with another checksum, so that its headers still chain for a later do_view_change. It installs the log once it holds every prepare of it, which repair brings (section 5), or once step 4 truncates the first op it lacks. When its own log is too far behind to be checked against the 64 headers, repair first brings the headers before them, back to its executed ops. It makes log_view durable in the superblock together with the headers of the log it installed, and rewrites them when it truncates (step 4). A replica that adopts a start_view does the same. Otherwise a replica that crashes before the installed prepares are in its WAL restarts with the new log_view and a shorter log, and that log can win the next view change over the replicas that hold a committed op (found by the model of T2.1.2, `models/vsr`).
4. Uncommitted ops in the suffix may or may not have been committed by the old primary. An op is kept unless the new primary collects a nack quorum (section 1) of nacks for it, which proves no replication quorum could have acknowledged it; then it and every later op are truncated. The nacks are read from the do_view_change messages, by the rule of nack_prepare (section 2): a sender nacks when its log ends before the op, it holds another prepare there, it holds the header but never wrote the prepare since its log was last cut, or it holds the prepare but not durably. A faulty slot never nacks, nor an op a replica that restarted with an uncertain head may have written before the crash and has not written since (section 5). An op whose prepare is corrupt everywhere but might have committed blocks the view change rather than risking data loss. No op at or below the highest commit of the do_view_change messages is ever truncated.
5. The new primary sends start_view with the headers of its last 64 ops, re-replicates the uncommitted suffix, and resumes; it commits the suffix in its view, from prepare_oks of that view (the order of VR Revisited, 02a O3). A replica adopts a start_view only if it can check its own log against the headers; if it cannot, repair brings the headers before them. It keeps its ops that agree, truncates the rest, and makes view, log_view and the headers durable. Then it takes status normal and sends prepare_ok for every durable uncommitted op it holds. It accepts the re-replicated prepares of earlier views because the installed headers name them.

Timeouts are deadlines on the monotonic clock, checked on every event-loop tick. They use deterministic exponential backoff (the base doubles on each consecutive firing, at most four times) with jitter derived from (group, replica, timeout, attempt) only, so the simulator reproduces them and the groups of a failed node do not fire together.

## 5. Repair, recovery and state sync

- **WAL repair:** a replica with a missing or corrupt prepare requests it by (op, checksum) from any peer. The hash chain tells it exactly which checksum to expect. As `granite_vsr::replica` implements it:
  - A replica repairs toward a log it knows the end of: the log a new primary installs, the log of a start_view it adopts, or, for a backup in status normal, its primary's log. A backup that sees a prepare beyond its log's end, or a commit number past it, asks its primary for the start_view, whose headers name the primary's last ops.
  - Headers come first. request_headers asks for the ops just before the first header known, and the answer is taken only if its last header is the parent of that first one, so the chain vouches for it whoever sent it. A backup asks back to its own last op; a replica checking its log against a view change's log asks back to its last executed op.
  - Then prepares, in op order: request_prepare for the next op, with the checksum its header names. A prepare is taken only if its checksum is that one and it extends the log's chain.
  - A replica answers request_prepare from memory or by reading its WAL. A read that finds the slot damaged marks it faulty: the replica then answers nothing for it, never nacks it, and repairs it in turn, writing the peer's copy back to the slot.
  - Repair runs in its own scheduling class, with one request in flight per replica, sent first to the replica the log came from (the primary in status normal) and, when no answer comes within a heartbeat interval, to the next replica, with backoff. That bounds the load it puts on the commit path. A damaged op that replay, or a new primary filling its pipeline, reads next is asked for first, as neither moves on without it. A damaged slot is read again on the first request for it only, since a read in flight makes the WAL refuse to write the peer's copy back, and the next request goes out as soon as a slot is written back or read whole.
  - An op older than the WAL holds is answered "not available": the asking replica needs state sync.
  - A replica whose log starts at a checkpoint, as after a restart or a sync, holds no log before it, but its WAL may still hold the ops before it, which a peer less than a WAL behind repairs from: it answers request_headers for them with the headers of its WAL that chain back from the checkpoint's header, each the parent of the next, and request_prepare by checksum. A peer short of the checkpoint thus completes its log from any one replica whose WAL still holds those ops, as from one whose log does; where the chain breaks, it answers "not available".
- **Recovery after crash:** load superblock, classify WAL slots (document 01), replay from checkpoint. A slot that the superblock headers name but whose prepare is missing or damaged is faulty and repaired; it does not make the head uncertain. If the head of the WAL is uncertain, enter `recovering_head` and learn the true head from a start_view before participating. A replica never votes on the basis of a log it cannot verify. A replica that was the primary of its log_view does not resume that view after a restart: its pipeline is lost, and resuming could assign again op numbers whose prepares it already sent. It takes status `recovering` and votes for the next view. As `granite_vsr::replica` implements it:
  - A restarted replica is in status recovering while it opens the superblock and recovers the WAL, and drops every message until both are done. It takes view and log_view from the superblock.
  - Its log goes on from the superblock's durable checkpoint, whose op's prepare header the superblock keeps (document 01 section 2), or from op 1 before the first checkpoint: the WAL's ops after it that chain to it and to one another, each op the superblock's headers name agreeing with them, and then the headers the superblock names that the WAL lacks, which repair brings. Ops of the WAL past that log, the leftovers on disk of a truncation, are dropped, unless the head is uncertain: then they stay in the WAL, each named by its checksum, until appends overwrite them, as one may be the only intact copy of a committed op. The replica serves such a copy to a peer's request_prepare for that checksum, and repair reads it as it would take a peer's answer. An op it holds whose slot is corrupt is faulty.
  - The head is uncertain, and the replica takes status recovering_head, when an op after its log may have been appended in log_view: the header ring's entry after the WAL's head is damaged (document 01); an entry up to the head is damaged and the slot holds no whole prepare of its op, or its slot is corrupt and its entry does not continue the log, as a lost header write keeps the entry before it (a hole); the WAL ends, or leaves the installed log, before the superblock's headers begin, so that what it holds cannot be checked against them; or past the log an entry names an op of log_view. Otherwise it takes the status of the edges 4 and 5 of section 1.
  - In recovering_head it sends no do_view_change, prepare_ok or nack_prepare (assertions), runs no timeout, and drops votes, do_view_change and prepares (section 2). It still answers request_headers and request_prepare from what it holds, never with a nack: after a crash of a whole group its copy of an op may be the only intact one, and the view change that ends recovering_head may need it. It asks the replicas in turn for the start_view; only a primary in status normal answers. When the start_view that answers is of a view below its own (its durable view is ahead of the group's, which no start_view of the group can fix), it sends a start_view_change for the view after its own: a vote two or more views past the group's, which makes the others join its view by the rule of section 4. The vote carries nothing of its log, and the replica stays in recovering_head. It adopts a start_view of its view or a later one as section 4 step 5 says, its log checked against the headers, which repair extends when it cannot be. A start_view of its own view will do: that view's primary holds every op the replica may have acknowledged in it. The log adopted holds every committed op, so what the replica may have acknowledged past it was never committed.
  - It loads the checkpoint's state from its root block, as a state sync does, and reads every block the state names before it executes again; then it executes the committed ops after the checkpoint again from its WAL. It knows as committed the checkpoint op and every op 8 or more before its log's head (the pipeline bound: the primary that prepared the head had committed them). A new primary reads into its pipeline from the WAL the ops of its log not known committed, so that it commits them in its view.
- **Grid repair:** request blocks by (address, checksum). A replica also scrubs its grid in the background at a fixed pace and repairs what it finds. As `granite_vsr::replica` implements it:
  - The replica owns the grid. The state machine writes its blocks through it, and the replica executes no further op until the block an op wrote is written. Its caller reads blocks with `Replica::read_block`; at most 4 reads are outstanding (`READS_MAX`), and one more is refused as busy.
  - A read that fails the grid's checks queues the block for repair and waits; once a peer's copy is written back, the read is submitted again. At most 16 blocks are queued, and the scrubber leaves room for one per read.
  - Repair asks one peer at a time, in its own scheduling class, with one request in flight, and the next peer when no answer comes within a heartbeat interval, as WAL repair does. A silent peer may be down for good, so the round starts again: the "not available" answers so far may come from reads that failed only once, and the replica reads its own copy of the block again, for the reads waiting on it or else as a scrub, queueing it again if that fails. A peer answers from a read of its own grid, checked against the reference.
  - A block is written back only if it passes every check of a read against the reference asked for: its own checksum, the reference's checksum, the address and the type. Any other block offered is dropped and counted.
  - A peer says "not available" only once it has executed the ops the asking replica has and written their blocks, so that answer never comes from a peer that has yet to write the block, unless the peer is syncing and may fetch it later (a peer behind answers only with the block, whole); the read then fails as below, and the scrubber finds the block again. When every other replica has answered "not available", no copy can repair the block. Each read waiting for it fails with `GridError::Unrepairable`, never with doubtful bytes, and the replica counts the block. The scrubber finds it again on its next cycle.
  - The scrubber reads every block the state machine names, one every 10 ms (`SCRUB_INTERVAL`): 100 blocks, 12.5 MiB, a second, so a full scrub of a 1 TiB grid (8,388,608 blocks) takes 83,886 s, 23 h 18 min. Each replica starts its tour at an origin derived from its group and index and keeps it, so replicas do not read the same block at once, and a block is read once per cycle. The pace is a deadline on the monotonic clock and the scrubber only reads, so it changes nothing stored: replicas with different scrub positions hold the same bytes.
- **Checkpoints:** every replica checkpoints at the same ops, each multiple of `checkpoint_interval_ops` (960), once it has executed the op and written its block (document 01 section 7), and executes nothing more until the checkpoint is durable. A replica takes op n into its WAL only while n is at most its durable checkpoint's op plus the WAL's 1024 slots, so its WAL never overwrites an op the checkpoint does not cover; a primary prepares no further either. The WAL ends 64 ops past the next checkpoint, more than the pipeline of 8.
- **State sync:** a replica that lags further than its peers' WALs reach cannot catch up by repairing its log. It copies the state of a checkpoint instead. As `granite_vsr::replica` implements it:
  - It learns that it lags so when its primary's commit or head (the op of a prepare or start_view) is more than 1024 ops past its log's last prepare: the op after its log is then outside the primary's WAL. Or when every other replica has answered a repair request "not available". A primary, and a new primary in its view change, never syncs: a view change whose new primary lags gives way to the next view. One that becomes the new primary while it asks goes on asking, and adopts a checkpoint only as a backup.
  - It then asks every peer for its latest durable checkpoint with request_sync_checkpoint, on the repair task, again on each repair timeout. A peer in status normal that is not syncing answers with sync_checkpoint.
  - It adopts a checkpoint only once a replication quorum of peers, itself not counted, named the same one (an assertion): one peer alone may be corrupt, or lie. The checkpoint must lie past every op the replica holds or may have acknowledged (another assertion): a checkpoint is of committed ops, and the replica no longer holds those it acknowledged. A quorum that names one no further means repair can go on from its log, and the sync ends.
  - Once nothing of its old state is in flight (no superblock update, checkpoint, block write, read of its caller's, or WAL operation), it makes the checkpoint durable in the superblock: its op, its op's prepare header and its references. That update is the commit point. A crash before it restarts the sync from the old state; a crash after it restarts from the new checkpoint and goes on loading it. The superblock never names two checkpoints, and the state is only ever loaded whole from one.
  - Its log then goes on from the checkpoint op: its WAL's head moves to that op (`Wal::reset`), the prepares it held are dropped, and repair brings the ops after it from the primary's log as for any backup. It acknowledges prepares after the checkpoint as soon as its WAL holds them durably.
  - It loads the state from the checkpoint's root block, read through grid repair like any block, then reads every block the state names, in the scrubber's order but without waiting between reads, writing back a peer's copy of each one it lacks or holds damaged. A block no peer can give makes the tour start again. Until every block was read whole it executes nothing, takes no checkpoint, serves no read of its caller's (`Replica::read_block` is refused as busy, and an assertion checks that no read completes), and answers request_block like any replica: with the block if it holds it whole, else "not available". Then it is a normal backup.
  - A restarted replica loads its checkpoint the same way, as it cannot tell a checkpoint it took from one it adopted and had not finished loading.

## 6. Clocks and timestamps

- Clock sampling is a node-level service: one sampler per node pair, shared read-only by all shards on the node, rather than every shard measuring separately. This is safe for determinism because only the primary reads the clock, and the value it picks travels inside the prepare. Until a node hosts several groups (document 04), each replica samples the clocks of its group's other replicas itself (`granite_vsr::clock`).
- Nodes exchange ping/pong with monotonic and wall-clock samples. Each replica computes, with Marzullo's algorithm, the interval of wall-clock offsets that agrees with a replication quorum of clocks. A primary whose own clock is outside that interval does not assign timestamps and steps down. As `granite_vsr::clock` implements it:
  - Every replica pings every other replica every 100 ms, in every status. The round trip, on the monotonic clock, bounds when the peer read the wall clock its pong carries, so a pong places the peer's wall clock within half the round trip of a value. A replica keeps each peer's latest sample, relative to its own monotonic clock so that a step of its own wall clock moves every sample with it, and uses it for 1 s.
  - Each sample, and the replica's own clock, is an interval of offsets from the replica's wall clock, widened by a tolerance of 10 ms either way: well above the discipline of section 0, far below a clock a second out. Marzullo's algorithm finds the smallest interval within the most of them. The clock is synchronised when a replication quorum of clocks, its own among them, agree on that interval; the synchronised clock is then the replica's wall clock moved into it, as TigerBeetle's is. When a replication quorum agrees on it without the replica's own clock, that clock is outside.
  - A primary whose clock is outside the interval steps down by falling silent: it sends neither commit heartbeats nor prepares, so its backups suspect it and change the view (section 4). While no replication quorum of clocks agrees, a primary assigns no timestamps but keeps its heartbeat; stepping down then would be abdication, which T2.2.14 did not adopt (open point O1 of document 02a).
- The primary assigns each prepare a timestamp `max(previous prepare timestamp + previous batch size, synchronised clock, hybrid-clock floor)`. Each event in the batch gets a distinct, strictly increasing timestamp below the prepare timestamp range's end. The batch size is the number of events the state machine counts in the body, at least one (`StateMachine::events`), and event i of a prepare of timestamp T has timestamp T + i. After a truncation the previous prepare is the last one the primary held, which is never lower than its log's last op's (timestamps increase along every log). Backups never read a clock: they take the timestamp from the prepare, and execution asserts invariant 5.
- The hybrid-clock floor is raised by timestamps received from clients and other groups (document 04). Until that is built (T5.2.5), it is a value the primary holds, raised only by the timestamps it assigns.
- Timestamps are u64 nanoseconds. They are the version numbers of versioned tables and the `_ts` of every row, so they are unique within a group and strictly increasing with op order.

## 7. Client sessions

Revised for hundreds to thousands of client processes.

- A client has a random u128 id. Its first write to a group is preceded by `register`, which goes through the log and creates a session in that group.
- **Sessions cover writes only.** Reads are idempotent, never enter the log (section 8) and need no session, so read concurrency per client is unlimited.
- Each session has one write request in flight, numbered consecutively. The session table is an internal LSM tree (replicated state) keyed by client id, storing the last request number and the last reply. Write replies are sparse result lists and usually tiny; they are stored inline up to 4 KiB and in referenced grid blocks above that. There is no separate client-replies zone.
- A duplicate of the last request returns the stored reply. An older request number is dropped. This gives exactly-once execution across retries and view changes.
- A session entry changes only when its request executes (commits), never when it is prepared: an uncommitted request may not survive a view change, and a table updated at prepare would then lock the client out. VR Revisited section 4.1 updates the table at prepare; TigerBeetle found this to be a liveness bug.
- Capacity: 16,384 sessions per group initially. When full, the least recently used session is evicted deterministically (by last request op) and that client re-registers on its next write.
- A client that needs concurrent writes to the same group opens several sessions.

## 8. Reads

- **Linearizable read (revised):** never written to the log. The primary notes its commit number when the read arrives, then waits until a replication quorum has acknowledged any message it sent after that moment (the next prepare under load, or a heartbeat that backups acknowledge when idle). That proves it was still primary when the read arrived. It then serves the read from state at or after the noted commit. Cost: at most one heartbeat interval of added latency when idle, none under load; no WAL writes, no clock or lease assumptions.
- **Snapshot read at T:** any replica with commit timestamp >= T. Does not go through the log.

## 9. Standbys and reconfiguration

- **Standby:** receives prepares, never votes, can be promoted. Cheap to implement; planned with the first replicated release.
- **Reconfiguration** (replacing, adding or removing replicas), checked by the model of T7.1.1 (`models/reconfigure`):
  1. A logged `reconfigure` op at op k names the new member set, in primary order. It takes effect at the next checkpoint boundary after k, op B. Every replica derives B from k alone, so the change takes effect at the same op on every replica.
  2. The old configuration commits the op and every op up to B, with its own quorums, and never prepares an op after B. Its view changes go on as before, before and after B.
  3. Each configuration is an epoch. Views are ordered by (epoch, view), every message carries its epoch, and a replica takes messages of its own epoch only. The new configuration starts at view 0 of epoch e + 1, whose primary is the first member of the new set (as VR Revisited §7.1.1; reusing the old view numbers could give two primaries of one view, §8.3). Its primary, quorums and nack quorum are those of section 1 for the new member count.
  4. A member of the new configuration enters epoch e + 1 once it knows op B is committed and holds the checkpoint at B: a new member by state sync (section 5), a member of both configurations from its own log or by repair. Only then does it vote, acknowledge or lead in epoch e + 1. Everything up to B is committed, so view 0 of the new epoch starts from the checkpoint with no view change, and the new configuration commits only ops after B.
  5. A removed replica stays in epoch e. Nothing it sends is taken by the new configuration, and its configuration can commit nothing after B, so it cannot disturb the group while it keeps running; it is shut down once B is committed.

  Without step 4, a new member that leads the first view of the new epoch starts it without the committed ops; without the stop at B in step 2, both configurations commit an op after B; with B taken differently on different replicas, a new primary starts without a committed op. The model shows each of these (its injected defects). The old configuration keeps taking requests until B, unlike VR Revisited §7.1, where it stops at the reconfigure op, because new members are synced beforehand (02a, D4).

## 10. Upgrades

- Every message and the superblock carry a protocol/format version.
- The cluster runs the minimum version supported by all replicas of a group; the switch to a new version is a logged op, so all replicas change behaviour at the same op.
- Binaries carry at least the previous release's state machine logic to replay old ops.

## 11. Invariants the simulator must check

1. At most one op is ever committed at a given op number in a group, across all views.
2. A committed op is never lost while a view-change quorum of non-corrupt replicas exists.
3. Every replica executes the same ops in the same order and reaches a byte-identical grid at each checkpoint.
4. A client request is executed at most once, and its reply is stable.
5. Timestamps are strictly increasing in op order.
6. A replica never acknowledges a prepare it has not made durable.
7. A linearizable read never returns state older than the latest write acknowledged before the read was sent.
8. With a healthy view-change quorum, a group accepts writes within 200 ms of its primary crashing (liveness, checked in simulation with realistic latencies and on real hardware). The simulator's `failover` scenario crashes the primary under load and measures the time to the first write the new view executes.
9. A single slow or partitioned backup never causes a view change. The `failover` scenario makes one backup slow, paused, or partitioned one way or both, for up to a second, and checks that no replica leaves status normal.
