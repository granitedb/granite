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

Filled in below from the recorded runs.
