# T2.2.7 checkpoint coordination and state sync: evidence

The design is in document 02 section 5 (Checkpoints, State sync) and the message table of section 2; the superblock's checkpoint header is in document 01 section 2, and the replica's checkpoint in document 01 section 7. The code is in `crates/vsr/src/replica.rs` (taking a checkpoint, the write hold, restarting from one), `crates/vsr/src/replica/sync.rs` (state sync), `crates/vsr/src/replica/grid.rs` (loading a checkpoint's blocks) and `crates/storage/src/superblock.rs` and `wal.rs`. The simulator scenarios are `sync`, `sync-crash` and `sync-exclusions` in `crates/sim/src/sync.rs`; the tests are in `crates/sim/tests/sync.rs` and `granite_vsr::replica`.

The seed runs below are of commit 20dbee7f, the card's last code commit, and of 790dadf0, the card merged with main plus one fix from the review before merging: a WAL write started while a sync adopted a checkpoint, still in flight when the adoption moved the WAL's head, stopped the replica on the assertion of `Wal::reset`; a replica now starts no WAL write while it adopts (`a_replica_adopting_a_checkpoint_starts_no_wal_write`). `sync` and `sync-crash` ran again on 790dadf0; `grid` and `sync-exclusions` ran on 20dbee7f only, as the fix changes nothing outside an adoption. Each ran from a copy of the tree without its git directory, so the runner prints "commit unknown". The machine is an Apple M4 Pro laptop (14 cores) shared with other work, so no timing here is a real-hardware number.

## The scenarios

Each seed runs a group of 3 and a group of 5. The last replica is cut off from the others from the start until another replica has executed op 1,224, two hundred ops more than a WAL holds (`wal_slot_count`), or until the faults stop; 2,120 requests take the group past its second checkpoint (`checkpoint_interval_ops` is 960). Every fault is on: message faults, connection resets, symmetric and asymmetric partitions, crashes at I/O boundaries with restarts, and storage faults on the grid and the WAL (bit flips, lost and misdirected writes, misdirected and failed reads, torn writes at a crash) within the bound of `crate::storage`. In `sync-crash` the lagging replica also crashes at random ticks while it syncs, up to 8 times, and restarts; these crashes stop with the other faults.

The checkers, besides those of the `replica` and `grid` scenarios (invariants 1, 2, 3 and 6, durable views, recovery to status normal, complete and identical logs, grid reads that return the bytes written):
- storage convergence: each time a replica takes or syncs to a checkpoint, its superblock roots and every block the state names are compared with those of the first replica to reach that checkpoint, byte for byte, except blocks an injected fault damaged;
- the executed ops agree, a synced replica's included (its state, restored from the root block, holds the digest of every op before the checkpoint);
- when the others passed the WALs before the faults stopped and the logs are then complete with the lagging replica alive, it adopted a checkpoint and took the second, 1,920, or synced to it.

## Gates

Each seed gate ran the `sim` binary built with `--profile sim` from that tree, in steps of `sim --scenario SCENARIO --jobs 4 --range FIRST COUNT`; together these are `cargo run --profile sim --locked -p granite-sim --bin sim -- --scenario SCENARIO --range 0 N`. Every fault was on and every checker active:

| Scenario | Commit | Seeds | Failed | Steps | Seconds per step |
|---|---|---|---:|---|---|
| `sync` | 790dadf0 | 0 to 9,999 | 0 | 10 of 1,000 | 147 to 295 |
| `sync-crash` | 790dadf0 | 0 to 9,999 | 0 | 10 of 1,000 | 153 to 265 |
| `sync` | 20dbee7f | 0 to 9,999 | 0 | 10 of 1,000 | 148 to 195 |
| `sync-crash` | 20dbee7f | 0 to 9,999 | 0 | 10 of 1,000 | 147 to 205 |
| `grid` (T2.2.6, again) | 20dbee7f | 0 to 99,999 | 0 | 40 of 2,500 | 259 to 349 |
| `sync-exclusions` | 20dbee7f | 0 to 9,999 | all, by design | 100 of 100 | 30 to 47 |

The gates of the card:
- A replica partitioned for longer than the WAL covers rejoins and reaches a byte-identical grid at the next checkpoint: `sync`, 10,000 seeds, 0 failed on each commit. Its checkers require two things: that a lagging replica that passed the WALs adopted a checkpoint and then took the second, 1,920, or synced to it; and that its superblock roots and blocks equal those of the first replica to reach each checkpoint. `a_replica_behind_the_wals_syncs_and_takes_the_next_checkpoint` checks the same for four seeds.
- A replica never adopts a checkpoint that a quorum has not confirmed: the assertion "a checkpoint that a replication quorum of peers did not name is never adopted" in `adopt_checkpoint` (`crates/vsr/src/replica/sync.rs`). `a_single_lying_peer_never_has_its_checkpoint_adopted` runs a single lying peer in the simulator, in groups of 3 and 5. `a_lagging_backup_adopts_only_a_checkpoint_a_replication_quorum_names` tests the rule, and `a_checkpoint_one_peer_names_is_never_adopted` the assertion.
- A crash at any point during sync leaves the replica able to restart or resume, never with a mix of two checkpoints that it treats as valid: `sync-crash`, 10,000 seeds, 0 failed on each commit, with the same checkers. A mix of two checkpoints would fail storage convergence and the executed-ops check. The phases its crashes hit are counted below.
- During sync the replica serves no reads and acknowledges no prepares beyond what it holds durably. For prepares, two assertions hold this: "a sync adopts a checkpoint past every op the replica may have acknowledged" and "at or before the checkpoint the log starts from"; `a_synced_replica_that_acknowledges_the_checkpoint_op_stops` tests the second. For reads, `read_block` (`crates/vsr/src/replica/grid.rs`) refuses every read with `Busy` while a sync runs, and the assertion "a syncing replica serves no reads" stops the replica if a read of its caller's completes while it loads a checkpoint (the adoption waits until no read is outstanding); `a_syncing_replica_refuses_reads` tests the refusal.
- Storage convergence holds at every checkpoint for all replicas that reached it: the checker of `sync` and `sync-crash`, above, held in all 20,000 seeds on each commit.
- Sync time for a 100 GiB data file over a 10 Gbit link, measured on real hardware: open. No real hardware was available, and no laptop number closes this gate.
- Commit latency on the healthy replicas during a peer's sync stays within 10% of baseline: `commit_latency_while_a_peer_syncs_stays_within_ten_percent` runs 16 seeds twice, in the simulator's data-center latency model, and compares the commit latency at the primary over the ops prepared after the lagging replica is let in. The baseline runs never let it in. On 20dbee7f the p99 was 2.60 ms over 14,308 ops with the replica out, and 2.12 ms over 14,249 ops while it synced and wrote back 976 blocks. That is 18% lower, within the 10% bound, which the test asserts; it passed again on 790dadf0 with the rest of the repository checks. It is a simulator number, not a real-hardware one.

`just check` passes on 790dadf0. On 20dbee7f it passed except `cargo deny`, which failed only on RUSTSEC-2026-0649, -0650 and -0659, for serde_json in `gateway/Cargo.lock`, which main fixes in 053abd1f.

## Runs excused from a liveness check

`sync-exclusions` runs, for each seed, the `sync` scenario and the `sync-crash` scenario with the liveness checks those scenarios skip, and reports which check each run was excused from and why. Its seeds "fail" by design: every one prints a summary of its runs. Over seeds 0 to 9,999, each label below excused the runs it names; the first column counts each seed once, however many of its four runs the label excused.

| Label | Seeds | sync, 3 | sync, 5 | sync-crash, 3 | sync-crash, 5 |
|---|---:|---:|---:|---:|---:|
| unrepairable | 125 | 113 | 1 | 117 | 1 |
| syncing with fewer than a replication quorum of peers live | 20 | 15 | 0 | 19 | 0 |
| a block whose only intact copy is down | 19 | 16 | 0 | 16 | 0 |
| fewer than a quorum out of recovering_head | 11 | 2 | 0 | 11 | 0 |
| stuck | 9 | 0 | 0 | 9 | 0 |
| a fetching replica's block whose only intact copy is down | 2 | 2 | 0 | 0 | 0 |

Why no repair could complete each excused run:
- unrepairable: a live replica lacks or holds damaged an op that no other live replica holds intact, in its log or in its WAL; its only intact copies were on replicas that went down, or were lost to the faults (a torn write at a crash, a damaged slot), so there is nothing to repair from.
- syncing with fewer than a replication quorum of peers live: a replica adopts a checkpoint only once a replication quorum of its peers names it, so that the checkpoint it adopts survives; with fewer live it must wait.
- a block whose only intact copy is down: a grid block whose every intact copy is on a down replica; no live replica can serve it.
- fewer than a quorum out of recovering_head: a replica that restarted with an uncertain head sends no do_view_change, prepare_ok or nack_prepare until it adopts a start_view (document 02 section 5); with fewer than a quorum of replicas out of recovering_head, no view change can gather the quorum it needs.
- stuck: an unrepairable op that too few live replicas may nack (those in recovering_head and those whose slot of it is damaged never do), and that no replica kept past its log. It may have committed, so by design the view change waits for a copy rather than truncate it (document 02 section 4). This blocks the view change, not a sync: in all 9 runs (`sync-crash`, group of 3) the lagging replica never adopted a checkpoint, and the same 9 seeds were stuck on 921bbcfa, before the request_headers change and its guard.
- a fetching replica's block whose only intact copy is down: a syncing replica's fetch waits on a block whose every intact copy is on a down replica.

The same seeds, without the liveness checks, also report how often the scenarios did what they are for. In the group of 3 the lagging replica never synced in 551 `sync` runs and 573 `sync-crash` runs; in the group of 5, in 299 of each. The crashes of `sync-crash` while a replica synced, summed over the seeds, came in these phases: asking for a checkpoint 4,780 times in the group of 3 and 42 in the group of 5, adopting one 0 and 0 times, and fetching its blocks 2,760 and 24 times. The crash armed for the adoption itself came before the commit point and restarted the sync 312 times (28 in the group of 5), came after it and resumed the fetch 757 times (59), and was overtaken by another crash 3,004 times (63).

## Seeds that once failed

The first gate runs of this card failed 19 seeds of `sync` and 22 of `sync-crash` in seeds 0 to 2,499. `seeds_that_once_failed_pass` runs one seed of each kind of failure:
- sync 1050: the convergence checker asked a replica for its checkpoint while its superblock was being opened (`Replica::checkpoint` is now `None` then);
- sync 678: a resent prepare at the checkpoint op was acknowledged again (only ops after the checkpoint the log starts from are);
- sync 1219: a peer whose log starts at checkpoint 960 sent headers from 960 on, and the receiver's window expected headers before it; then the prepares up to 960, which only that peer's WAL still held, were refused (the window may start at a checkpoint op whose header starts it, and a replica serves by checksum the prepares up to its checkpoint that its WAL holds);
- sync 1028: a lagging replica of 3 with one peer alive (excused, below);
- sync-crash 415: a block asked of a syncing replica that had executed less than the asker, which stayed silent (it now answers with what it holds, the block or "not available");
- sync-crash 372: a sync crash after the faults stopped (the plan stops them);
- sync-crash 1461: a block whose only intact copy went down for good with its replica (excused, below);
- sync 6396: op 19's only intact copy was in the WAL of a replica that went down for good; a lagging replica could repair nothing before the checkpoint its one live peer restarted from, as that peer answered "not available" for every header before it. A replica now serves those headers from its WAL when they chain back from the checkpoint's header, so the lagging replica repairs ops 1 to 18 and stops at op 19, excused as unrepairable. `a_lagging_replica_repairs_from_a_peer_wal_before_its_checkpoint` runs the same faults without the damage and completes its log from the one live peer.
