# T2.2.5 recovery and `recovering_head`: evidence

The design is in document 02 section 5 (recovery after a crash, `recovering_head`) and section 1 (the status diagram); the WAL side is in document 01 section 1 (Recovery). The code is in `crates/vsr/src/replica.rs` (`Replica::recover`, `adopt`, `install`, the `written` bound on nacks) and `crates/storage/src/wal/recovery.rs`. The simulator scenarios are `recovery` and `recovery-exclusions` in `crates/sim/src/recovery.rs`; the tests are in `crates/sim/tests/recovery.rs` and `granite_vsr::replica`.

All runs below are of commit 09c140c8. The seed runner prints "commit unknown" because the runs used a copy of the tree without its git directory. The machine is an Apple M4 Pro laptop (14 cores) shared with other work, so no timing here is a real-hardware number.

## The `recovery` scenario

Each seed runs four configurations: groups of 3 and of 5, each in two kinds.

- **Damaged head:** message faults (drop, delay, duplicate, reorder), partitions, crashes with restarts, and WAL faults (torn writes at each crash, bit flips, lost and misdirected writes, misdirected and failed reads). At every other crash of the run's damaged replica, a bit is flipped either in the header ring's entry of its last op (the head becomes uncertain) or in that op's prepare (the head is certain and the slot faulty), outside the faults' bound.
- **All at once:** every replica crashes at the same time, at a seed-drawn moment between 10% and 80% of the fault phase, with torn writes and message faults.

The checkers:
- invariants 1 and 2: no committed op is truncated, the primary of each view holds every committed op, and executed prefixes agree;
- invariants 3 and 6, as in the `replica` scenario;
- durable views;
- after the faults stop, every replica returns to status normal with complete, identical logs within a bounded virtual time;
- complete logs hold every committed op, the all-at-once crash included;
- every restart whose head the checker's own document 01 recovery finds uncertain took `recovering_head`.

## Gates

### 1. Seed gate 100,000 with crashes combined with a torn or corrupted head: invariants 1 and 2 hold

```
$ sim --scenario recovery --range <first> 10000      # first = 0, 10000, ..., 90000
scenario recovery, commit unknown: 10000 seeds, 0 failed      # each of the ten chunks
```

Each chunk took 11 to 14 minutes at `nice -n 19` under the shared test lock.

### 2. A replica in `recovering_head` sends no do_view_change and no prepare_ok (assertion and test)

- **The assertions:** `Replica::send` panics when a replica in `recovering_head` sends a do_view_change, prepare_ok or nack_prepare (for example "a replica in recovering_head sends DoViewChange"), and `acknowledge` panics with "an uncertain head acknowledges nothing".
- **The test:** `a_replica_in_recovering_head_sends_no_do_view_change_and_no_prepare_ok` gives a replica in `recovering_head` votes, a do_view_change and prepares, and checks that it sends no start_view_change, do_view_change, prepare_ok or nack_prepare.
- **The assertions fire:** `a_replica_in_recovering_head_that_sends_a_do_view_change_stops` and `a_replica_in_recovering_head_that_acknowledges_stops` (`should_panic`) show it.

```
$ cargo test -p granite-vsr --lib recovering_head -- --nocapture
test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 35 filtered out
```

### 3. Skipping `recovering_head` and voting immediately violates invariant 2 within 10,000 seeds (injected bug)

- **The patch:** `let uncertain = false && uncertain;` after the log walk in `Replica::recover`, so an uncertain head recovers as certain, votes and acknowledges at once. The scenario's direct check for a missed `recovering_head` is switched off, so only the invariants can catch it.
- **The run:** the same scenario, built from the patched tree:

```
$ sim --scenario recovery --range 0 10000
scenario recovery, commit unknown: 10000 seeds, 21 failed: 1111 1361 1918 2160 2182 3282 4083 4226 4533 4635 4859 4905 5147 5914 6075 6432 7329 8097 8612 9463 9889
```

Every failure is a lost committed op (invariant 2):
- 17 seeds: "replica r truncated op k, which was committed" (the first, seed 1111: "5 replicas, damaged heads, WAL faults, network faults and crashes: replica 1 truncated op 81, which was committed");
- 2 seeds: "the primary p of view v lacks committed op k";
- 2 seeds: the assertion "an executed op is in every later view's log".

### 4. A replica with a certain head goes straight to normal recovery; `recovering_head` is entered only when needed (counter in a scenario test)

`recovering_head_is_entered_only_when_the_head_is_uncertain` runs seeds 0 to 31 of the damaged-head kind in groups of 3 and 5, 64 runs in all. It counts every restart and checks each against the simulator's own document 01 recovery of the replica's WAL:

```
$ cargo test -p granite-sim --test recovery -- --nocapture
137 restarts, 13 in recovering_head, 13 with the head uncertain (4 of them with a WAL short of the superblock's headers), 0 in recovering_head with it certain; heads damaged: 10 header entries, 17 prepares
test result: ok. 14 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 66.77s
```

The test asserts that the restarts in `recovering_head` are exactly those with an uncertain head and that none had a certain head (`(head, needless) == (uncertain, 0)`). Each run's checker also fails if a restart with an uncertain head did not take it.

### 5. All replicas of a group crashing at once and restarting recover to a committed state that includes every op acknowledged to a client (seed gate 10,000)

The all-at-once kind is part of every seed of gate 1, so it ran in all 100,000 seeds, 0 failed. The check that complete logs hold every committed op covers the crash of the whole group.

### 6. After faults stop and crashed replicas restart, every replica's log is complete and identical within a bounded virtual time, including an op whose only intact copy was on a crashed replica (liveness check in 10,000 seeds) (from T2.2.4)

```
$ sim --scenario replica --range 0 10000
scenario replica, commit unknown: 10000 seeds, 0 failed
```

`an_op_whose_only_intact_copy_crashed_is_repaired_after_the_restart` (`crates/sim/tests/recovery.rs`) pins the case where the only intact copy of an op is on a crashed replica.

### 7. The status transition diagram is in document 02 and each edge has a test

The diagram and its table of edges are in document 02 section 1. Each edge names its test in `crates/sim/tests/recovery.rs`:

- `edge_new_to_normal`;
- `edge_normal_to_view_change_and_back`;
- `edge_restart_to_recovering`;
- `edge_recovering_to_normal`;
- `edge_recovering_to_view_change`;
- `edge_recovering_to_recovering_head`;
- `edge_recovering_head_to_view_change`, which `recovering_head_adopts_a_start_view_and_takes_status_normal` in `granite_vsr::replica` backs up.

`no_other_edge` checks that no other transition occurs. All 14 tests of the file pass (output under gate 4).

## Runs excused from the liveness check

The checks of invariants 1 and 2 run in every seed. Only the liveness check, which expects the group to recover within a bounded time after the faults stop, is skipped where recovery cannot happen. The `recovery-exclusions` scenario fails exactly those seeds, so it lists them with the reason:

```
$ sim --scenario recovery-exclusions --range 0 10000
scenario recovery-exclusions, commit unknown: 10000 seeds, 16 failed: 216 534 607 1094 1826 3232 3632 4085 4522 5119 5380 7846 8765 9146 9425 9567
```

- **"unrepairable" (10 seeds):** no live replica holds an op intact, so no repair can complete the log.
- **"stuck" (none in this range):** a reason the scenario also reports, for an op damaged everywhere that fewer than a nack quorum can nack. Such an op blocks the view change rather than risk losing data (document 02 section 4).
- **"fewer than a quorum out of recovering_head" (6 seeds):** more replicas restarted with an uncertain head than a view-change quorum allows. Only a start_view can end `recovering_head`, and no quorum is left to make one.

## Seeds that once failed

The gate runs on earlier commits of the card found these seeds; each now runs in a test:
- `seeds_that_once_stalled_recover`: 163, 2415, 3451, 4522 and 7272 of the `recovery` scenario.
- `seeds_that_once_failed_pass`:
  - 24564: a restarted replica nacked an op it had acknowledged before the crash;
  - 24959: a lost header write hid a hole in the middle of the log;
  - 32747: the checker compared a truncation with ops committed in later views;
  - 89659.
- `a_new_primary_keeps_its_last_headers_held`: seed 291 of the `replica` scenario.
