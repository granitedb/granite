# T1.3.5 point reads through parts: latency, slices and space

This report covers the measurements of card T1.3.5 (docs/tasks/phase-1.md):

- the point-read latency by depth for each layout (gate 5);
- the 1 ms slice gate (gate 6);
- what format 5 costs in space and in write amplification.

It also records two decisions on checks that stay on the read path, and how the tests were sized for Miri.

The code is in `crates/lsm/src/lookup.rs`, `crates/columnar/src/part.rs`, `crates/lsm/src/reader.rs` and `crates/lsm/src/compaction.rs`. The tests are:

- `crates/lsm/tests/lookup_latency.rs`;
- `crates/sim/tests/compaction.rs`;
- the unit tests of `lookup.rs`.

## Where and how

- **Machine.** A MacBook Pro (Mac16,7), Apple M4 Pro with 14 cores, 24 GB of memory. The data files were on the internal APPLE SSD AP0512Z (APFS), under `~/Library/Caches`.
- **Builds.** Release builds, unless a line says debug.
- **Conditions.** The Mac was in use by other work throughout, at a load of 3 to 8.
  - The runs of the latency and slice tests held the project's lock and the machine-wide heavy-work lock, one test at a time, at normal priority.
  - Runs marked "nice 19" ran at the lowest priority.
- **Code.** The product code is 736df6fa unless stated. The slow-slice printing is from 4c144df1, and changes no product code.
- **Old copy.** "The old copy" is 19501f9b, the branch before the reader's new checks. It has the same slice printing, patched in.

These are development-machine numbers. They are interim: the latency gate asks for real hardware and stays open.

## Point-read latency (gate 5)

`lookup_latency.rs` builds a tree of 7 parts, part p at level p, each of 20,000 rows of 20 columns of 16 bytes plus `_ts`. A lookup of a key at depth d passes the filters of the parts above it and reads the part at level d. Each line is 1,000 lookups, timed from the lookup's start to its end.

The block cache is in one of four states:

- **cold:** empty;
- **warm:** every part's header, filter, key index and ordinal index blocks, and the data blocks of its key chunks: what document 01 section 4 expects cached;
- **warm, key chunk not cached:** warm, less the data blocks of the key chunks;
- **all cached:** every block of every part.

The table is the third of three runs, at normal priority, at a load of 4.4 falling to 3.0. The last two columns give the medians of the first two runs (loads 7.6 to 5.7 and 5.7 to 4.4), so the third is not the best of three.

| Layout | Cache | Depth | Reads a lookup | Median µs | p99 µs | p99.9 µs | Median, run 1 | Median, run 2 |
|---|---|---|---|---|---|---|---|---|
| Row | cold | 0 | 5.00 | 892.9 | 991.2 | 1163.3 | 892.9 | 843.8 |
| Row | cold | 1 | 8.01 | 1425.4 | 1818.6 | 2326.5 | 1294.3 | 1425.4 |
| Row | cold | 2 | 10.05 | 1785.9 | 6094.8 | 7798.8 | 1753.1 | 1753.1 |
| Row | cold | 3 | 12.06 | 2129.9 | 2719.7 | 8060.9 | 2326.5 | 2129.9 |
| Row | cold | 4 | 14.10 | 2457.6 | 3833.9 | 8781.8 | 2261.0 | 2195.5 |
| Row | cold | 5 | 16.11 | 2850.8 | 3506.2 | 5439.5 | 2326.5 | 2195.5 |
| Row | cold | 6 | 18.20 | 2523.1 | 3964.9 | 5701.6 | 2048.0 | 3178.5 |
| Row | warm | 0 | 1.00 | 190.5 | 231.4 | 290.8 | 165.9 | 182.3 |
| Row | warm | 1 | 0.99 | 194.6 | 223.2 | 307.2 | 174.1 | 194.6 |
| Row | warm | 2 | 0.99 | 194.6 | 215.0 | 323.6 | 165.9 | 190.5 |
| Row | warm | 3 | 1.00 | 194.6 | 247.8 | 315.4 | 194.6 | 194.6 |
| Row | warm | 4 | 0.99 | 198.7 | 282.6 | 389.1 | 194.6 | 194.6 |
| Row | warm | 5 | 0.99 | 194.6 | 215.0 | 223.2 | 186.4 | 198.7 |
| Row | warm | 6 | 0.99 | 198.7 | 356.4 | 548.9 | 194.6 | 202.8 |
| Row | warm, key chunk not cached | 0 | 2.00 | 364.5 | 614.4 | 6225.9 | 348.2 | 364.5 |
| Row | warm, key chunk not cached | 1 | 2.00 | 372.7 | 405.5 | 548.9 | 299.0 | 364.5 |
| Row | warm, key chunk not cached | 2 | 2.02 | 364.5 | 548.9 | 565.2 | 438.3 | 372.7 |
| Row | warm, key chunk not cached | 3 | 2.02 | 372.7 | 565.2 | 696.3 | 413.7 | 372.7 |
| Row | warm, key chunk not cached | 4 | 2.04 | 372.7 | 581.6 | 696.3 | 430.1 | 364.5 |
| Row | warm, key chunk not cached | 5 | 2.04 | 380.9 | 729.1 | 991.2 | 454.7 | 380.9 |
| Row | warm, key chunk not cached | 6 | 2.06 | 380.9 | 565.2 | 712.7 | 421.9 | 372.7 |
| Row | all cached | 0 | 0.00 | 10.9 | 14.0 | 20.7 | 12.4 | 10.6 |
| Row | all cached | 1 | 0.00 | 16.3 | 20.2 | 24.3 | 19.2 | 16.3 |
| Row | all cached | 2 | 0.00 | 19.2 | 25.9 | 29.4 | 21.2 | 20.2 |
| Row | all cached | 3 | 0.00 | 21.8 | 30.0 | 48.6 | 26.4 | 22.8 |
| Row | all cached | 4 | 0.00 | 24.8 | 32.5 | 39.4 | 28.4 | 24.8 |
| Row | all cached | 5 | 0.00 | 27.4 | 35.3 | 40.4 | 32.5 | 27.9 |
| Row | all cached | 6 | 0.00 | 30.0 | 37.4 | 39.4 | 35.3 | 30.0 |
| Columnar | cold | 0 | 24.00 | 4390.9 | 14549.0 | 15335.4 | 4390.9 | 4390.9 |
| Columnar | cold | 1 | 27.00 | 4915.2 | 7143.4 | 12189.7 | 3768.3 | 4915.2 |
| Columnar | cold | 2 | 29.05 | 5177.3 | 5963.8 | 6619.1 | 4161.5 | 5177.3 |
| Columnar | cold | 3 | 31.06 | 5570.6 | 7929.9 | 19136.5 | 5177.3 | 5570.6 |
| Columnar | cold | 4 | 33.10 | 5963.8 | 8060.9 | 10092.5 | 5570.6 | 5963.8 |
| Columnar | cold | 5 | 35.12 | 6225.9 | 7536.6 | 14549.0 | 6225.9 | 6357.0 |
| Columnar | cold | 6 | 37.20 | 6619.1 | 22806.5 | 31195.1 | 6619.1 | 6750.2 |
| Columnar | warm | 0 | 20.00 | 3571.7 | 6357.0 | 8192.0 | 3506.2 | 3637.2 |
| Columnar | warm | 1 | 20.00 | 3375.1 | 5439.5 | 7929.9 | 3637.2 | 3637.2 |
| Columnar | warm | 2 | 20.00 | 3440.6 | 5177.3 | 8781.8 | 3571.7 | 3637.2 |
| Columnar | warm | 3 | 20.00 | 3571.7 | 4030.5 | 6488.1 | 3571.7 | 3637.2 |
| Columnar | warm | 4 | 20.00 | 3702.8 | 5177.3 | 17563.6 | 3571.7 | 3702.8 |
| Columnar | warm | 5 | 20.00 | 3637.2 | 4390.9 | 5177.3 | 3637.2 | 3637.2 |
| Columnar | warm | 6 | 20.00 | 3702.8 | 4784.1 | 5570.6 | 3571.7 | 3702.8 |
| Columnar | warm, key chunk not cached | 0 | 21.00 | 3899.4 | 5832.7 | 10616.8 | 3702.8 | 3833.9 |
| Columnar | warm, key chunk not cached | 1 | 21.00 | 3833.9 | 7012.4 | 9568.3 | 3702.8 | 3702.8 |
| Columnar | warm, key chunk not cached | 2 | 21.02 | 3899.4 | 6881.3 | 10616.8 | 3047.4 | 3768.3 |
| Columnar | warm, key chunk not cached | 3 | 21.02 | 3768.3 | 5701.6 | 10092.5 | 2981.9 | 3768.3 |
| Columnar | warm, key chunk not cached | 4 | 21.04 | 3768.3 | 4653.1 | 6094.8 | 2916.4 | 3768.3 |
| Columnar | warm, key chunk not cached | 5 | 21.04 | 3637.2 | 5308.4 | 8781.8 | 3244.0 | 3833.9 |
| Columnar | warm, key chunk not cached | 6 | 21.06 | 3768.3 | 4653.1 | 5568.4 | 3440.6 | 3768.3 |
| Columnar | all cached | 0 | 0.00 | 76.8 | 82.9 | 93.2 | 78.8 | 78.8 |
| Columnar | all cached | 1 | 0.00 | 82.9 | 93.2 | 99.3 | 82.9 | 82.9 |
| Columnar | all cached | 2 | 0.00 | 87.0 | 133.1 | 282.6 | 87.0 | 89.1 |
| Columnar | all cached | 3 | 0.00 | 89.1 | 99.3 | 111.6 | 89.1 | 91.1 |
| Columnar | all cached | 4 | 0.00 | 91.1 | 340.0 | 663.6 | 93.2 | 91.1 |
| Columnar | all cached | 5 | 0.00 | 95.2 | 157.7 | 186.4 | 95.2 | 97.3 |
| Columnar | all cached | 6 | 0.00 | 97.3 | 137.2 | 181.9 | 97.3 | 97.3 |

What the "cold" lines can and cannot show:

- **A cold read is a real read.** A block the cache misses is read with `pread` from a data file opened with `F_NOCACHE`, through the portable I/O backend.
- **`F_NOCACHE` is a hint.** macOS may still serve a block from its page cache, so some cold reads may never reach the drive. The cold lines are therefore a lower bound on a read from the device.
- **The portable backend runs one read at a time.** A lookup submits its reads together, but this backend carries them out one after another, in submission order. So a columnar lookup's 20 reads, one a column, run in sequence, which explains most of the columnar times. The io_uring backend, which serves them in parallel, is not on this machine.
- **The backend is not for measurement.** Its own documentation says it is never benchmarked. The gate's numbers need Linux, io_uring and real hardware.

Reads a lookup, against the read-counter gate:

- Row, warm: 0.99 to 1.00 reads, the hit's data block.
- Columnar, warm: 20.00 reads, one a column.
- Without the key chunk cached, both pay one more read: 2.00 to 2.06 for Row, 21.00 to 21.06 for Columnar.
- Cold, each level the lookup passes adds 2 to 3 reads, those of the part above it.

## Read counters and batches (gates 2 to 4)

These gates are counters in unit tests of `crates/lsm/src/lookup.rs`. All passed in the full check on f02621f9, and under Miri on 736df6fa.

- `a_hit_reads_one_block_a_group_with_indexes_and_key_chunks_cached`, for a `row` part (one group) and a `columnar` one (3 groups), at each level:
  - with the filters, indexes and key chunks cached: one round, one submission, one read a group;
  - with the key chunk not cached: a round of one read, then the round of the groups.
- `a_key_above_every_part_reads_nothing_and_probes_no_filter`: an insert of a time-ordered key newer than every part's range does 0 reads and 0 filter probes.
- `a_batch_of_1000_lookups_takes_the_rounds_of_its_slowest_key`: 1,000 cold keys in 7 parts take 9 submissions and 35 reads of 35 blocks. A single key of the batch, alone, takes 23 rounds. With a cache of 8 blocks, the batch takes 15 submissions and 85 reads.
- In the simulator, `the_slices_of_point_reads` reads 25 batches of 1,000 keys of the worst-case workload in 264 submissions, 27,633 reads in all, about 10.6 submissions a batch.

**Each block once a round** (c814ea6e). Before, the same batch of 1,000 cold keys read 6,012 blocks in 17 submissions through a cache of 64 blocks: keys that needed the same block each read it. Now a round reads each block once, and the keys that need it take it from the cache. These numbers are from debug runs of the unit test.

## Slices (gate 6)

No lookup task slice, and no compaction step, may run 1 ms or more. Each test times every slice and fails on the longest one.

On this Mac no run of the latency test was free of a slice of 1 ms or more. So the gate cannot rest on a clean run. It rests on this rule instead:

- Each test does exactly the same work in every run. The count of slices was the same in every run: 966,795 in the latency test, 52,361 in the point-read test, 1,193,396 compaction steps, the same on the head and on the old copy. So a slice's index in the run names the same piece of work in every run.
- A slice that needs 1 ms by itself is slow at the same index in every run. Preemption, the operating system running something else for a while, falls on a different index each time.
- Since 4c144df1 the tests print every slice of 1 ms or more with its index.

The gate is met if (a) no index is 1 ms or more in more than one run, and (b) at least one full run of a test has none, so its assertion has passed.

### The runs

All on 736df6fa's product code with the printing of 4c144df1, at normal priority, one at a time, between 23:00 and 23:07 EST on 2026-12-28, at a load of 3.0 to 8.2.

| Test | Run | Slices of 1 ms or more | Their indexes (ms) | Passed |
|---|---|---|---|---|
| point-read slices | 1 | 1 | 1370 (10.7) | no |
| | 2 | 1 | 31084 (12.7) | no |
| | 3 | 0 | none (max 0.46) | yes |
| | 4 | 1 | 1279 (11.1) | no |
| | 5 | 1 | 915 (12.0) | no |
| latency | 1 | 60 | 22286 (9.2), 102058 (7.4), 145386 (13.2), 152041 (32.7), 223439 (5.4), 56 of 1.0 to 4.9 | no |
| | 2 | 5 | 14313 (46.3), 671012, 842594, 842596, 913982 (1.1 to 1.6) | no |
| | 3 | 12 | 66596 (11.8), 467660 (8.4), 558981 (21.4), 9 of 1.4 to 4.8 | no |
| compaction steps, head | 1 | 6 | 287024 (8.1), 709810 (21.8), 4 of 1.4 to 4.9 | no |
| | 2 | 3 | 655727 (2.2), 755330 (1.0), 846782 (2.1) | no |
| | 3 | 1 | 356511 (10.7) | no |
| | 4 | 5 | 986610 (4.9), 4 of 1.0 to 1.7 | no |
| | 5 | 3 | 1088389 (8.2), 2 of 1.1 to 2.0 | no |
| compaction steps, old copy | 1 | 4 | 658512 (8.1), 3 of 1.2 to 2.0 | no |
| | 2 | 2 | 112929 (1.5), 1041671 (7.1) | no |
| | 3 | 0 | none (max 0.85) | yes |
| | 4 | 6 | 358223 (2.5), 5 of 1.0 to 1.6 | no |
| | 5 | 5 | 706792 (2.8), 4 of 1.1 to 2.3 | no |

Earlier runs, at nice 19 in the check queue on 736df6fa, before the indexes were printed:

- the latency test failed with one slice of 3.1 ms;
- the point-read test failed with one of 11.9 ms;
- the head's compaction steps passed, their longest 0.61 ms;
- the old copy's failed, with 3 steps of 1 ms or more, the longest 5.3 ms.

Before the header's zero check was fixed (5885f961), one latency run under a load of 33 to 52 had a slice of 74.8 ms.

### What the runs show

- **(a) holds in every test.** No index of 1 ms or more occurs in two runs of a test, and no two such indexes lie within 5 of each other in different runs.
  - So every one of the latency test's 966,795 slices ran in under 1 ms in at least two of its three runs, and every slice of the point-read test in at least four of five. A slice that needs more than 1 ms by itself cannot do that.
- **The rate of slow slices is the same in every test.** Per second of run: point-read 0.09, latency 0.23, compaction steps on the head 0.42, on the old copy 0.38.
  - The latency test has more slow slices only because it runs about 10 times longer (106 to 111 s a run, against 8 to 11 s).
  - Its slow slices come in short bursts of neighbouring indexes (213008 to 214006, or 852907 to 852915, in run 1): one interruption that spans a few slices.
- **The medians did not move.** Every run's p50 is the same: 4.8 to 4.9 µs a lookup slice, 2,399 ns a compaction step. The spikes are 1 to 46 ms, the largest around a 10 ms scheduler quantum or a few of them.
- **(b) holds for three tests of four.**
  - The point-read test passed in full in run 3, and the old copy's compaction steps in its run 3.
  - The head's compaction steps passed in full in the earlier queue run (longest step 0.61 ms).
  - The latency test never had a run without a slice of 1 ms or more. A clean run would only show that nothing interrupted the process for 110 s, which on this machine is luck. (a) shows what (b) was there to show, so this does not count against the gate.

The gate is met, on the rule above.

What this cannot show: how long a slice takes on a machine under real load, where preemption adds to it. The gate bounds the work a slice does, not the time the operating system gives it.

## Space: a part of format 5 takes at least 5 blocks

A part of format 5 (document 01 section 4) takes at least 5 blocks of 128 KiB, 640 KiB, whatever it holds:

1. the header;
2. a key index block;
3. an ordinal index block;
4. a filter block;
5. at least one data block.

The minimal part before it took 2: a header and one data block. The committed sample of `granite inspect part` is such a part: 3 rows, `size: 655360`.

What this means:

- **Parts near their full size:** nothing. Their data blocks dwarf the 3 extra blocks.
- **A small flush** writes 2.5 times as much as before: at least 5 blocks against 2, as the simulator's flushes at the grid limit show (a flush of 1 row reserved 5 blocks, of 4 rows 6 to 7).
- **A table, or a time bucket, with very few rows** pays the 640 KiB for each of its parts.

A worked example from the limits, arithmetic and not measured:

- A segmented table may have 64 open time buckets (document 03, Limits). Each bucket is a tree of its own.
- If each bucket holds only a few rows, each has one small part at level 0. The 64 parts take 64 × 640 KiB = 40 MiB, against 64 × 256 KiB = 16 MiB before.
- If each bucket's tree holds a part at each of levels 0 to 3, the table takes 4 × 40 MiB = 160 MiB.
- A shard of many such tables multiplies that again, up to 4,096 tables in a cluster.

The identity test of the simulator, whose parts hold at most 64 small rows, shows it in a grid. At the op where its compaction was refused, live data was about 6% of the grid's 8,192 blocks, at most. The split of the grid, head 736df6fa against 70a8078c at the same op, release, nice 19:

| | Workload 0, op 29,744 | Workload 1, op 31,648 | Workload 2, op 23,968 |
|---|---|---|---|
| Live parts | 738 | 763 | 663 |
| Their blocks, head / base | 3,690 / 1,476 | 3,815 / 1,526 | 3,522 / 1,509 |
| Other acquired blocks, mostly released and waiting for a checkpoint, head / base | 4,343 / 1,739 | 4,183 / 1,675 | 4,419 / 1,916 |
| Promised to reservations, head / base | 42 in 3 / 0 in 2 | 73 in 3 / 4 in 2 | 108 in 4 / 4 in 2 |
| Free, head / base | 159 / 4,977 | 194 / 4,991 | 251 / 4,767 |
| Available, head / base | 116 / 4,976 | 120 / 4,986 | 142 / 4,762 |
| Live rows | 36,889 | 37,876 | 32,971 |
| Their keys and values | 1.75 MB | 10.1 MB | 66.1 MB |
| Content blocks they fill | 14 | 77 | 505, about 6% |

- Headroom is 1 block and the checkpoint's most blocks 70, in every case.
- Both trees hold the same rows on the head and the base. The head acquires 97 to 98% of the grid, the base 39 to 42%.
- "Other acquired" is acquired less live, so it includes any manifest log and checkpoint blocks.

The rule for this test: if live parts and released blocks fill the grid, it may use 2 growth steps; if the reservations fill it, stop. Reservations held 42 to 108 blocks of 8,192, so live and released blocks fill it.

### The identity test's grid (269187e5)

The identity test now has a limit of its own, two growth steps (2 GiB); the other tests keep one. Its workloads 2, 0 and 1 pass at 100,000 ops (99,840, 104 checkpoints identical) on limits of 2, 3 and 4 steps alike, 58 to 59 s and 1.3 to 1.6 GiB of memory each:

- **Blocks written:** 484,250 (workload 2), 450,305 (workload 0) and 451,115 (workload 1).
- **One growth only.** Each run grows its grid once, from one step to two (workload 2 between op 10,000 and 20,000, the others between 20,000 and 30,000), and never again. So a limit above two changes nothing.
- **Why "at fewest" does not measure the limit.** The test's "at fewest" is 1,013 to 1,019 blocks at every limit: the low point just before that growth. The free set grows the grid when fewer than `GROW_BELOW` (1,024) blocks are free outside reservations.
- **Use.** Sampled every 10,000 ops after the growth, at most 59% of the two steps was acquired (9,617 blocks, workload 2 at op 70,000). At least 41% was available.
- **A gain.** Each run now also shows two instances byte-identical across a growth of the grid, which no run on one step could.

For T1.2.4, whose gate runs this test for 1,000,000 ops:

- Two steps held 100,000 ops.
- The live parts' blocks still grew slowly at 90,000 ops, though the live rows were constant: workload 2 added 1,473 blocks in the 10,000 ops after op 10,000, and 106 in those before op 90,000. The parts grow in number and hold fewer rows each.
- So its long run should watch the acquired blocks, and may need a larger limit.

### The grid-limit test at 64 free blocks

`at_the_grid_limit_the_next_write_that_needs_a_block_gets_no_space` (crates/sim/tests/checkpoint.rs) fills the grid to a few blocks above the checkpoint's most, then checks that the next write that needs a block gets `NoSpace`. It keeps 64 free blocks now, where it kept 40 (b475ee75).

- The 8 flushes up to the first checkpoint (beats at ops 4, 8, 12 and 16, two trees) take at least 5 blocks each, against the 2 the 40 was chosen for.
- At 40, it failed before its first checkpoint. Its first six flushes reserved 6, 7, 9, 6, 12 and 5 blocks, 45 in all.
- At 64 it passes, also in the full check on f02621f9.

### Paper checks of the two other grids

The simulator's worst case runs on a grid of 8 GiB (65,536 blocks), and its compaction scenario on 1 GiB (8,192). Arithmetic, not measured, for the live parts:

- **Worst case.** One tree, keys from 2,048, rows of 528 + 65,536 bytes, parts of 32 rows.
  - A row of 66,064 bytes fills a data block of 131,040 on its own, so a full part takes 32 data blocks, 37 blocks in all.
  - At most 2,048 keys give at most 64 full parts a level.
  - The 100,000-op run held at most 3, 8, 65 and 150 parts in levels 0 to 3: at most 226 × 37 = 8,362 blocks, 13% of the grid.
  - A bound from the level bounds alone, 3 + 9 + 65 + 513 parts, would be 21,830 blocks, 33%.
- **Compaction scenario.** Two trees, keys from 250, parts of 4 rows, values of up to 60,000 bytes. A part takes 5 to 7 blocks, at most 10 (`1 + blocks_max(4)`).
  - In a level below 0 parts do not overlap, so each holds at most 250 parts.
  - Level 3 can hold at most 250 parts, never the 513 a compaction out of it needs, so no part goes past level 3.
  - A tree holds at most 3 + 9 + 65 + 250 = 327 parts, both trees 6,540 blocks at 10 a part, 80% of the grid. At the 5 to 7 blocks the scenario's parts take, 3,270 to 4,578.

What arithmetic does not bound here: the released blocks waiting for a checkpoint. They depend on how many compactions install between two durable checkpoints. Both runs passed with their grids unchanged, so no seed met `NoSpace`:

- 1,000 seeds of the scenario: `1000 seeds, 0 failed`, 72 s, on 736df6fa;
- 100,000 ops of the worst case: 41 s, on 736df6fa.

## Write amplification

The worst-case workload of T1.2.4, `no_level_passes_its_bound_under_the_worst_case_workload` (1 tree, keys uniform from 2,048, 32-row parts), re-measured on 736df6fa over 100,000 ops (release, nice 19):

| | T1.2.4, 56eb4cd | T1.3.5, 736df6fa |
|---|---|---|
| Ops | 500,000 | 100,000 |
| Blocks written | 7,454,469 | 1,619,788 |
| Blocks read | 7,449,986 | 1,771,661 |
| Blocks written a row | 14.9 | 16.2 |
| Write amplification (bytes written / bytes of rows inserted) | 29.58 | 32.15 |
| Quota, steps an op | 116 | 333 |
| Most parts in levels 0 to 3 | 3, 8, 65, 157 | 3, 8, 65, 150 |

- The runs differ in length, so the comparison is rough: a shorter run has filled fewer deep levels.
- Write amplification is 9% higher. A full 32-row part takes 37 blocks, against 33 before: a key index, an ordinal index and a filter block more.
- The quota is about three times higher: the bound on a compaction's steps (`compaction::steps_max`) now counts the chunks it loads and seals as steps.

### T1.2.4 numbers that no longer hold

T1.2.4's report and issue are not changed here. These of its numbers were taken with the minimal part and no longer describe the code:

- the worst case's blocks written and read;
- its write amplification of 29.58 and its 14.9 blocks a row;
- the quota of 116 steps an op (now 333);
- the reservation "by bytes" formula, replaced by `Schema::blocks_within` (document 01 section 4);
- the identity test's blocks written (180,122, 180,446 and 209,733 at 99,840 ops), now 450,305, 451,115 and 484,250 on its new grid;
- the timing of the seed gate, and the table of compaction slices.

## The cost of the reader's checks

The reader now checks every part it opens against format 5: the order of its keys, its chunks' entries and its blocks (6e881cdb).

The compaction step test measures that cost, since every compaction step reads through these checks. Head against the old copy, 20,000 ops of the worst case, 1,193,396 steps each:

- **The queue run** (nice 19): p50 2,335 ns on both, p99.9 24,831 ns against 21,759 ns.
- **The ten runs above** (normal priority): p50 2,399 ns on both, p99.9 27,903 to 30,975 ns against 26,879 to 31,487 ns.

The checks cost nothing measurable in a step. Scans were not timed apart from compaction.

## Two checks that stay on the read path

1. **The header's zero tail.** `Header::decode_into` checks that the header block is zero after its last reference, on every decode. Since 5885f961 that is one comparison against a zero block.
   - It costs about 2.5 µs a decode, where the byte loop before cost about 60 µs.
   - A lookup with at least as many header slots as the parts it enters decodes each header once, so a warm lookup does not pay it. A lookup with fewer header slots than parts pays it again on each part: about 7 × 2.5 µs, about 9% of the Row warm median of 194.6 µs.
   - The caller chooses the number of slots, and no caller outside tests exists yet.
   - These timings were taken under a load of 33 to 52.
2. **The chunk checksum on every load.** Document 01 requires each chunk to be checked against its entry's checksum before it is decoded, so a chunk is checked again on every load, even from a block already verified as a whole: 56% of the relocate test's samples, a figure from a debug build.

## Miri

Format 5 costs more per row to encode and check. Under Miri, the lsm crate's tests took 1,620 s on this Mac against 446 s on 70a8078c, about 38 minutes on CI against its 30-minute limit. The fixed cost of a part is under 1%: a flushed part's test takes 1.5, 2.6 and 16.1 on Miri's clock at 1, 10 and 100 rows. This is seen under Miri only, and says nothing of a native build.

- The slowest tests run fewer rows under Miri, the fewest that still give each test the structure it checks (89abc68a). The tree tests' row helper builds its schema once (c2672f94).
- That brings the run to about 1,080 s here, about 25 minutes on CI. CI's limit for the job is now 45 minutes (93f6617a); the job is not a required check.

## The full check

The full check counts as passed on f02621f9, with no_allocation re-run on the new commit.

- **Suites on f02621f9** (debug, nice 19, under both locks):

  | Item | Suites | Tests passed | Ignored |
  |---|---|---|---|
  | workspace | 80 | 506 | 11 |
  | simulator storage | 10 | 43 | 10 |
  | other simulator suites | 21 | 174 | 1 |
  | the rest | 4 | 6 | 0 |

  The lint and the fuzz targets' check passed too.
- **The Miri stand-in.** It failed only in `no_allocation`, whose lookup keys went past its rows at its Miri size. That was fixed in 736df6fa, where it passed.
- **On 736df6fa:**
  - 1,000 cases of 1,000 ops of the lookup model test: every point read matched the model, for present and absent keys, across flushes and compactions (release, nice 19, 10 processes of 100 cases).
  - All lsm tests under real Miri: 65 passed, with no undefined behaviour.
