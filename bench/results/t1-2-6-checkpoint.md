# T1.2.6 checkpoint and replay: evidence

The code is in `crates/lsm/src/checkpoint.rs` (the sequence), `crates/lsm/src/manifest.rs` (its log encoded one block per step), `crates/storage/src/wal.rs` (the wrap assertion), and in the simulator: `crates/sim/src/manifest.rs` (`Store`: the data file with its superblock and WAL), `crates/sim/src/flush.rs` (`Shard`: the write entry point, prepares and replay) and `crates/sim/src/checkpoint.rs` (the `checkpoint` scenario). The tests are in `crates/sim/tests/checkpoint.rs`.

The machine is an Apple M4 Pro laptop (14 cores, 24 GiB), shared with other work. Every timing below is laptop evidence, not real hardware.

## The sequence

`granite_lsm::checkpoint::Checkpoint`, document 01 section 7:

1. `start`: the manifest takes the blocks of its changes, or of a rewrite of its log; then the free set releases its last encoding, takes the blocks of the new one and freezes.
2. One step per block: the manifest's log blocks, then the free set's chain from its last block to its first. The caller writes each block and hands back its reference.
3. A sync: the caller waits for every write and fsyncs.
4. The superblock update, with the checkpoint op, the manifest's newest log block and the free set's first chain block. It is the commit point.
5. `committed`: the blocks released before the checkpoint become free, and the WAL learns the durable checkpoint.

Recovery (`Store::recover`, `Shard::replay`): open the superblock; read the free set's chain into a set built empty; load the manifest's log; recover the WAL; start the compactions that start after the checkpoint op; replay every op from the checkpoint op plus one to the WAL's head, read from the WAL and applied as the first time.

The write entry point (`Shard::admits`) takes op `n` only while `n <= checkpoint op + 1,024`. `Wal::append` asserts the same once told of a durable checkpoint.

## Gates

### 1. Seed gate 100,000 with crashes at any I/O boundary and torn writes, every key read against the reference model

The `checkpoint` scenario (`crates/sim/src/checkpoint.rs`):
- Every op goes through the WAL first: its prepare is durable, so the op is acknowledged, then it is applied to two compacting trees (beat every 4 ops, checkpoint every 16, parts of 4 rows).
- Seeds run 320 ops, values up to 60,000 bytes on even seeds; seeds whose remainder by 8 is 7 run 1,104 ops so that the WAL wraps.
- Faults: torn writes at the crash, and latency on a tenth of the operations, which reorders completions.
- The crash step is drawn from the seed: half the seeds among every step (WAL, flush and compaction writes, growth, the checkpoint), half among the checkpoint's steps.
- After the crash only the data file is left. Recovery opens the superblock, reads the free set and the manifest, recovers the WAL and replays every op after the checkpoint.
- The checker: the WAL's head is at or past the last acknowledged op; the free set holds exactly the blocks of the live parts, the manifest's log and its own encoding; every key of every tree (250 per tree) reads the reference model's value for the ops up to the head; after the remaining ops, every key again, and the parts, the manifest's root and the free set equal the run without a crash.

Command, run as a launchd job in 10 chunks of 10,000 seeds (`t1-2-6-gate.sh` in the notes folder):

```
cargo run --profile sim --locked -p granite-sim --bin sim -- --scenario checkpoint --range <first> 10000
```

Run on commit 2dbaa3ee (copied out of git for the launchd job, so the runner prints "commit unknown"), 4 December 2026, 02:56 to 07:04 local time, at nice 19 with load averages around 35 from other work:

```
seeds 0 to 9999:      scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 10000 to 19999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 20000 to 29999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 30000 to 39999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 40000 to 49999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 50000 to 59999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 60000 to 69999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 70000 to 79999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 80000 to 89999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
seeds 90000 to 99999: scenario checkpoint, commit unknown: 10000 seeds, 0 failed
```

100,000 seeds, 0 failed.

### 2. A crash at every distinct I/O site of the checkpoint sequence

The store names every step at which the process may crash (`granite_sim::manifest::SITES`). The checkpoint's sites are the submission of a manifest block and of a free set block, a block write's completion, the fsync's submission and completion, each superblock copy's write and fsync, each copy's read back, and the point after the superblock update and before the released blocks become free.

Test `a_crash_at_every_site_of_the_checkpoint_sequence_recovers`: for seeds 0 (long values), 1 (short values) and 7 (the WAL wraps; in a release build), it crashes at a step of every one of those 18 sites, in the middle of the run, and the scenario's checker holds each time.

The crash sites of the seed gate's draws, seeds 0 to 9,999 (`crash_sites_of_the_scenario`):

```
GRANITE_FIRST=<first> GRANITE_SEEDS=1000 cargo test --release --locked -p granite-sim --test checkpoint crash_sites -- --ignored --nocapture
```

Ten runs of 1,000 seeds on 2dbaa3ee, summed:

```
      1  growth
   1745  flush or compaction write submitted
   1325  flush or compaction write completion
   1488  WAL
    286  checkpoint: manifest block submitted
    264  checkpoint: free set block submitted
    593  checkpoint: block write completion
    255  checkpoint: fsync submitted
    287  checkpoint: fsync completion
    270  checkpoint: superblock copy 0 write
    305  checkpoint: superblock copy 0 fsync
    298  checkpoint: superblock copy 1 write
    275  checkpoint: superblock copy 1 fsync
    305  checkpoint: superblock copy 2 write
    295  checkpoint: superblock copy 2 fsync
    271  checkpoint: superblock copy 3 write
    286  checkpoint: superblock copy 3 fsync
    295  checkpoint: superblock read back copy 0
    280  checkpoint: superblock read back copy 1
    285  checkpoint: superblock read back copy 2
    305  checkpoint: superblock read back copy 3
    286  checkpoint: superblock committed, released blocks not yet free
  10000  in all
```

Every checkpoint site is drawn at least 255 times. Growth is drawn once because it is a rare step of a run; growth is not a checkpoint site and no test targets a crash there.

### 3. Replay is deterministic

Test `replay_is_deterministic`: for seeds 0 to 3, two runs crash at the same step. Their data files have the same hash (`Disk::hash`). Each is recovered and replayed, and the bytes of every memtable (`Memtable::bytes`, mutable and frozen, of each tree) are identical between the two. The memtables hold rows.

### 4. The WAL never wraps over a prepare no durable checkpoint covers

- Assertion: `Wal::append` panics with "the log overwrites only ops a durable checkpoint covers" once told of a durable checkpoint (`Wal::checkpointed`). A formatted store has its checkpoint at op 0, and every committed checkpoint and every recovery tells the WAL.
- Backpressure: the write entry point `Shard::admits(n)` is false when `n` is beyond the durable checkpoint op plus 1,024 slots.
- Test `a_slow_checkpoint_holds_writes_back_before_the_log_wraps`: ops 1 to 15 run; the checkpoint at op 16 is slow, so op 16 and later are appended but not applied. The entry point holds back op 1,025, the first that would overwrite op 1. Once ops 16 to 1,024 are applied, their checkpoints commit up to op 1,024 and op 1,025 is taken.
- Test `an_append_over_an_op_no_durable_checkpoint_covers_fails_an_assertion`: the same, with op 1,025 appended past the entry point, panics.
- The interval bound itself: `crates/base/src/constants.rs` asserts at compile time that the checkpoint interval (960) is below the WAL slots (1,024) minus the pipeline (8) minus one compaction interval (32).

### 5. Superblock before the manifest blocks are durable, as a deliberate defect, fails within 1,000 seeds

Patch `bench/results/t1-2-6-bugs/superblock-first.patch`: after the free set's last block is submitted, `Checkpoint::step` goes straight to the superblock update and never asks for the sync.

```
git apply bench/results/t1-2-6-bugs/superblock-first.patch
cargo run --profile sim --locked -p granite-sim --bin sim -- --scenario checkpoint --range 0 1000
scenario checkpoint, commit unknown: 1000 seeds, 9 failed: 81 100 192 215 445 624 678 901 994
```

Run on 2dbaa3ee with the patch, 4 December 2026. The first, seed 81: "the free set reads back: Mismatch". The others: the free set or a manifest block fails verification after recovery (`Mismatch` 8 times, `Checksum` once). Without the patch the same seeds pass (gate 1).

### 6. Recovery time for a full WAL of 1 KiB-row prepares on real hardware

OPEN: needs real hardware. Laptop evidence on the simulated disk, test `recovery_time_of_a_full_log` (`cargo test --release --locked -p granite-sim --test checkpoint recovery_time -- --ignored --nocapture`):

```
1024 prepares, 1024000 rows, 993 MiB: superblock, free set and log recovered in 140.9 ms; prepares read, decoded and inserted in 268.1 ms
```

The simulated disk is memory, so this is the CPU cost of recovery (checksums, classification, decoding, memtable inserts), not device time. On real hardware the run needs the shard on the real I/O backend, which comes with the shard inside a replica (T2.3.1): the superblock, the WAL recovery, the grid and the WAL reads are already generic over `granite_io::Storage`; the simulator's `Store` is what drives them here.

### 7. No checkpoint task slice exceeds 1 ms

MET. Every slice does at most a fixed amount of work, whatever the number of parts or the grid's size:

| Slice | Work, at most |
|---|---|
| start (`Manifest::checkpoint`) | a room check and swaps: block counts come from the parts, changes and their bytes, counted as they change |
| work: old log and dropped changes let go (`Manifest::tidy`) | 200 (`TIDY`) blocks released or changes dropped |
| manifest block (`Manifest::encode`) | the entries of one block, and one block taken from the free set |
| work: the free set's encoding taken (`FreeSet::checkpoint_step`) | one block of the old encoding released and one of the new taken |
| free set block (`FreeSet::encode`) | one block's bitset words |
| sync, superblock | no work in the sequence |
| work: released blocks freed (`FreeSet::durable_step`) | 1,000 (`DURABLE_WORDS`) bitset words, only words that hold a released block |

Test `each_step_of_a_checkpoint_does_a_bounded_share_of_its_work` counts the steps for 20,000 parts of the largest keys, three in four replaced (so the log is rewritten), over a 1 TiB grid with a block released in each of 20,000 words. The work comes in exactly those shares:

```
150 steps let go of 171 log blocks and 30000 changes, 171 manifest blocks, 9 steps take the free set's 9 blocks, 20 free the released blocks
```

Measured slices, CPU time without I/O, test `the_slices_of_a_checkpoint` (the second checkpoint, the one that rewrites the log; a 64th of the grid released):

```
cargo test --release --locked -p granite-sim --test checkpoint the_slices -- --ignored --nocapture
GRANITE_GRID=1024 cargo test ... ; GRANITE_GRID=16384 GRANITE_PARTS=20000 cargo test ...
```

| Slice | 4,000 parts, 16 GiB | 4,000 parts, 1 TiB | 20,000 parts, 16 TiB |
|---|---|---|---|
| start | 0.2 µs | 0.3 µs | 0.6 µs |
| work: old log and dropped changes let go | 41.8 µs (30) | 47.2 µs (30) | 77.5 µs (150) |
| manifest block | 21.6 µs (35) | 21.1 µs (35) | 79.8 µs (171) |
| work: the free set's encoding taken | 1.7 µs (1) | 0.3 µs (9) | 1.2 µs (129) |
| free set block | 2.5 µs (1) | 25.7 µs (9) | 41.5 µs (129) |
| sync | 0.0 µs | 0.0 µs | 0.2 µs |
| superblock | 0.0 µs | 0.1 µs | 0.5 µs |
| work: released blocks freed | no released word in the measured checkpoint | 1.2 µs (2) | 1.8 µs (33) |

The longest slice at each size, with the number of such slices in brackets. Machine load during the run: `uptime` right after it gave load averages 10.50 13.61 18.38, with this run at nice 19. Laptop numbers, so they say the slices are small, not what real hardware gives; the bound itself is the table above and the step-count test.

Before this change the start did all the work that grew with size at once: 563 µs at 4,000 parts and 16 GiB, 4.7 ms at 20,000 parts and 16 TiB, and the commit 573 µs at 16 TiB (load about 60).

### 8. At the grid's size limit the next write that needs a block gets `no_space`

Test `at_the_grid_limit_the_next_write_that_needs_a_block_gets_no_space`: a store whose grid limit is one growth step (1 GiB). After the first growth, other data takes every block but 40. Ops of long rows run until a beat's flush reservation is refused with `Refused::NoSpace`, which changes nothing. Then:
- the free set asks for no growth and the grid stays at 1 GiB;
- every key of both trees reads back the model, through the memtables and the parts;
- a crash and a reopen recover the WAL with its head at the refused op; replaying the ops before it gives every key of the model of those ops.

## Standard gates

- `just check`: passes on 2dbaa3ee (577 tests in its test step; lint, docs and deny pass). CI has not run.
- Determinism: no clock, randomness or hash map in the new lsm and storage code; assertions stay on in release.
- Formats: no on-disk change. The manifest's blocks are byte for byte as before (the entries are packed in the same order); the superblock's record is the existing format version 2, now with the checkpoint's references filled in. Document 01 sections 2 and 7 describe it.
- Bounded: the checkpoint holds no table of its own; the WAL's wrap is backpressure at the write entry point, with a test.
- Dependencies: none added.
