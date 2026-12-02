# T1.2.4 compaction: the quota argument, level bounds and write amplification

This report has two parts:

- the written argument that the compaction quota keeps every level within its bound (gate 4);
- the write amplification of the uniform workload (gate 7), and the laptop measurements of the step times (gate 5).

The code is in `crates/lsm/src/compaction.rs` and `crates/lsm/src/tree.rs`. The tests are in `crates/sim/tests/compaction.rs`.

## The scheme

- **Part size.** A tree has a fixed `rows_max`, the most rows a part holds.
  - The memtable refuses a new key beyond `rows_max` rows, with the same typed `Full` error as when its arena is full. So a flushed part holds at most `rows_max` rows.
  - Compaction cuts its output parts at `rows_max` rows.
  - A data block holds at least one row, so a part has at most `rows_max` data blocks and a header. `Tree::new` asserts `rows_max <= 5,459`, the most data blocks a header lists.
- **Targets.** Level 0 is kept at G_0 = 1 part, and level N at G_N = 8^N parts.
- **Halves.** The compaction interval of I ops (32) is split into two halves of I/2 ops:
  - the first half compacts out of levels 0, 2 and 4;
  - the second half compacts out of levels 1, 3 and 5.

  So a level is never read by one compaction while another writes it.
- **Start.** At the start of a half (after the beat, or after the checkpoint at a checkpoint op), the tree starts a compaction out of each level of that parity that holds more than its target.
  - It merges one part of level N with every part of level N+1 that overlaps it.
  - Out of level 0 it takes the oldest part.
  - Out of a deeper level it takes the part with the fewest overlaps in level N+1, the first in key order among equals.
- **Install.** The beat at the end of the half installs the compaction: the inputs leave the manifest and the outputs enter it.
- **Pacing.** After every op the shard runs `Tree::quota()` steps of each tree's compactions. A step reads one input block or writes one output block.

## Claim 1: output parts never outnumber input parts

A compaction of k + 1 input parts reads at most (k + 1) · rows_max rows. It writes at most that many, since merging only drops rows (a key in both levels keeps the newer row). It cuts a part every rows_max rows, so it writes at most ceil((k + 1) · rows_max / rows_max) = k + 1 parts.

`Compaction::install` asserts this ("no more parts out than in").

## Claim 2: level N ≥ 1 never holds more than G_N + 1 parts

Look at level N between two consecutive starts of the compaction out of it. These starts are one interval apart, at the start of the same half.

- Exactly one start of a compaction into level N (out of level N−1) falls between them, in the other half. Its install removes k parts of level N and adds at most k + 1 (claim 1), so level N gains at most 1 part.
- The compaction out of level N removes one part of N whenever, at its start, N held more than G_N parts.
- Nothing else changes level N.

Let c be the count at a start. The count at the next start is at most:

- c − 1 + 1 = c, if c > G_N;
- c + 1 ≤ G_N + 1, if c ≤ G_N.

The count starts at 0, so it is at most G_N + 1 at every start. Within an interval it is at most the larger of these values, because the inflow and the outflow each change it once. So level N never holds more than G_N + 1 parts.

The interval of a checkpoint differs only in where the half's compactions start: after the checkpoint, at the same op. That does not change which compactions run.

## Claim 3: level 0 never holds more than G_0 + 2 = 3 parts

- Level 0 gains one flushed part per interval, at the beat, before the first half's compactions start.
- In the interval of a checkpoint it gains two: the checkpoint finishes the flush the beat started (document 01 section 7). Then the next interval gains none, because no flush is left in progress at its beat.
- The compaction out of level 0 removes one part per interval whenever level 0 is over G_0.

By the same induction as claim 2, with an inflow of at most 2 per interval followed by 0, level 0 holds at most G_0 + 2 parts.

## Claim 4: a compaction takes at most 10 parts out of level 0, and at most 9 out of a deeper level

- **Out of level 0.** The part may overlap every part of level 1, which holds at most G_1 + 1 = 9 parts (claim 2). So the compaction takes at most 10 parts.
- **Out of a level N ≥ 1, into a level of n_B ≤ 8 G_N + 1 parts.**
  - Level N holds n_A > G_N parts. Within each level the parts are disjoint intervals of keys.
  - The overlapping pairs (a, b) of the two levels number at most n_A + n_B − 1. Walk both levels in key order: each overlapping pair is a step of the merge of the two lists, and the walk ends after n_A + n_B − 1 steps at most.
  - So the part with the fewest overlaps overlaps at most (n_A + n_B − 1) / n_A = 1 + (n_B − 1) / n_A ≤ 1 + 8 G_N / (G_N + 1) < 9 parts.
  - The overlap is a whole number, so at most 8, and the compaction takes at most 9 parts.
- **Into level 6.** Level 6 has no compaction out of it. It holds the tree's data, so the bound n_B ≤ 8 G_5 + 1 = 262,145 holds only while the tree's data fits that many parts. For example, with `rows_max` = 5,459 that is about 1.4 billion rows.
  - Beyond that, `Compaction::start` fails its assertion that a compaction takes at most 9 parts ("the tree is full").
  - This is the tree's capacity limit, like the manifest's `parts_max`.

`Compaction::start` asserts both bounds for every compaction.

## Claim 5: the quota covers the worst case

- A compaction reads each input block once and writes each output block once.
- With at most i inputs and at most i outputs (claim 1), each of at most rows_max + 1 blocks, it takes at most 2 i (rows_max + 1) steps.
- The first half runs at most one compaction out of each of levels 0, 2 and 4: 2 (10 + 9 + 9)(rows_max + 1) = 56 (rows_max + 1) steps.
- The second half, out of levels 1, 3 and 5: 54 (rows_max + 1) steps.
- The quota is therefore ceil(56 (rows_max + 1) / (I/2)) steps per op. Over the I/2 ops of a half, every compaction of the half finishes before the beat that installs it.

These checks hold the argument in place:

- `Compaction::step` asserts that every compaction stays within its step bound.
- The simulator's `Shard::apply` runs exactly the quota after each op and asserts at every half that no step is left ("the quota suffices").
- The tree's unit test `two_instances_write_the_same_blocks_however_their_steps_fall` (schedule 0) does the same.

The quota is in steps of one block. It is a worst-case provision: a step that has nothing left to do ends the op's compaction work early. If the disk cannot keep up, the beat waits for the steps still left, which is backpressure on the commit path, as in document 01 section 3.

## Reservations

Each compaction reserves its output blocks when it starts, in level order. The reservation is the smaller of two bounds:

- **By rows:** i (rows_max + 1) blocks.
- **By bytes:** floor(D · S / (S − L + 1)) + 2i, for D input data blocks, S = 131,032 bytes of rows per data block and L = 66,070, the longest row with its length fields.
  - Every output data block but a part's last holds more than S − L bytes, because the next row did not fit.
  - The inputs hold at most D · S bytes of rows.

The install gives back the blocks the compaction did not use. At the end of each interval every reservation has been given back, the flush's included, so the free set's reservation cursor starts again from the first block.

## Measurements

**Machine.** Apple M4 Pro laptop (14 cores, 24 GB), macOS. Every run was at nice 19, while the user's other projects kept the load average between 12 and 50. This is not real hardware (document 06 section 0).

**Binaries.** Release builds of commits 18022c3, e989733 and 56eb4cd. The compaction code is the same in all three; the later two change only the tests.

### Worst case and write amplification (gates 4 and 7)

`no_level_passes_its_bound_under_the_worst_case_workload` in `crates/sim/tests/compaction.rs`:

- **Workload.**
  - Production intervals: a beat every 32 ops, a checkpoint every 960.
  - Parts of 32 rows.
  - Each op writes one row of the longest key (528 bytes) and the longest value (65,536 bytes) to one tree.
  - Keys are drawn uniformly from 2,048.
- **Checks.**
  - At every checkpoint, every level holds at most `parts_bound(level)` parts.
  - `Shard::apply` runs exactly the quota (116 steps per op for 32-row parts) and asserts at every half interval that no step is left.
- **Runs.**

| Run | Commit | Ops | Most parts per level 0..6 | Bounds | Result |
|---|---|---|---|---|---|
| `GRANITE_OPS=500000` | 56eb4cd | 500,000 | 3, 8, 65, 157, 0, 0, 0 | 3, 9, 65, 513, 4,097, 32,769, 262,145 | passed, 620 s |
| full size, stopped | e989733 | 1,920,000 checked, of 10,000,000 | 3, 8, 65, 157, 0, 0, 0 | as above | every checkpoint up to op 1,920,000 within bounds; stopped by hand, the machine too loaded to finish |

The 500,000-op run wrote 7,454,469 blocks and read 7,449,986.

- **Write amplification of this uniform workload: 29.58.** That is bytes written (blocks × 128 KiB) per byte of rows inserted (66,064 bytes a row).
- A data block holds only one row this long, so half of each block is empty. Counted in blocks, it is 14.9 blocks written per row inserted: the flush, then about 9 per level for the three levels the tree reaches.

The full size, 10,000,000 ops, is **still open**.

### Byte identity (gates 1 and 2)

`two_instances_have_byte_identical_files_at_every_checkpoint`:

- **Shape.** Production intervals, parts of 64 rows.
- **Workload.** Up to 2 rows per tree per op, keys drawn uniformly from 20,000, values of up to 64, 500 or 4,000 bytes.
- **The two instances.**
  - The first has no latency and no extra reads.
  - The second has latency on a third of its disk operations (up to 40 µs of virtual time) and 3 reads of random part headers after every op.
- **Comparison.** At every checkpoint, the whole-file hash of each data file (`Disk::hash`).

Run with `GRANITE_WORKLOADS=<w>,1 GRANITE_OPS=100000` (rounded down to whole checkpoints: 99,840 ops), on commit 56eb4cd:

| Workload | Checkpoints identical | Blocks written |
|---|---|---|
| 0 | 104 of 104 | 180,122 |
| 1 | 104 of 104 | 180,446 |
| 2 | 104 of 104 | 209,733 |
| 3 | 104 of 104 | 179,952 |
| 4 | 104 of 104 | 179,984 |
| 5 | 104 of 104 | 210,274 |
| 6 | 104 of 104 | 179,782 |
| 7 | 104 of 104 | 180,064 |
| 8 | 104 of 104 | 211,111 |
| 9 | 104 of 104 | 180,264 |

The full size, 100 workloads of 1,000,000 ops, is **still open**.

**Injected bug (gate 8).** `t1-2-4-bugs/wall-clock-choice.patch`: on odd microseconds of the wall clock, `choose` takes the last of the parts with the fewest overlaps instead of the first. The default size of the test (2 workloads of 2,880 ops) fails with "workload 0: the files differ at the checkpoint of op 960".

A first variant, `t1-2-4-bugs/wall-clock-first-part.patch`, takes the first part of the level on odd microseconds. It fails even earlier, at the assertion that a compaction takes at most 9 parts.

### Model test (gate 3)

`model_test_reads_through_compactions_give_the_model`:

- **Workload.** The `compaction` scenario's workload: parts of 4 rows, a beat every 4 ops, a checkpoint every 16, keys drawn from 250.
- **Reference.** A `BTreeMap` per tree.
- **What is read.**
  - When: after every half interval and after a quarter of the other ops, so many reads happen while compactions are in progress.
  - Every key, keys the model lacks, the whole range and 16 random ranges, each read through the memtables and the parts on the disk.
- **Run.** `GRANITE_CASES=100` on commit 56eb4cd: "100 cases of 1000 ops: 62416 checks, 31707328 key reads, 48122 half intervals with compactions, deepest level 3", passed, 525 s.

The gate size, 1,000 cases (`GRANITE_FULL=1`), is **still open**.

### Seed gate (gate 6)

`cargo run --profile sim --locked -p granite-sim --bin sim -- --scenario compaction --range 0 10000` on commit 18022c3 printed "10000 seeds, 0 failed", in 351 s.

Each seed:

- runs 320 ops into two trees, with parts of 4 rows, so the trees reach level 2 and deeper;
- crashes, with torn writes, at a step drawn from those taken while a compaction is in progress.

After recovery, and again after replaying the ops since the checkpoint, the checkers require:

- the free set holds exactly the blocks of the live parts, the manifest log and its own encoding;
- reading through the parts gives exactly the newest row of every key written up to the checkpoint;
- every part's rows are in strict key order, and every row lies within its part's timestamps;
- after the replay, the manifest, its root and the free set equal the run without a crash.

Injected bugs, both run on seeds 0 to 99, all 100 of which failed:

- `t1-2-4-bugs/leak.patch`: an install that never releases the last input block. Seed 0 fails with "the free set holds 524 blocks, the parts, the log and the free set 257".
- `t1-2-4-bugs/older.patch`: a merge in which the older row wins on equal keys. Seed 0 fails with "tree 0 reads 146 keys through its parts, 146 were written up to op 320, or other values".

### Slices (gate 5)

`the_slices_of_compaction`, 100,000 ops of the worst case (commit e989733):

| Measured | Steps | p50 | p99.9 | Max | At 1 ms or more |
|---|---|---|---|---|---|
| the tree's step alone | 2,844,620 | 1,295 ns | 13,183 ns | 12,800,709 ns | 12 |
| the step with its simulated I/O | 2,844,620 | 7,871 ns | 56,831 ns | 22,181,583 ns | |

The structural bound: a step reads one block, or fills and writes one output block, so it copies at most one block of rows.

The 12 steps over 1 ms are 4 in a million. Their size, about 13 ms, matches the time the scheduler takes a process at nice 19 off its core while the load average is about 45. That attribution is not proven: the measurement uses the wall clock, not thread CPU time.

This gate, and p99.9 loop iteration under 5 ms, stay **open**: they need real hardware and a real event loop.
