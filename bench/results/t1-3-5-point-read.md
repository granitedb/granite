# T1.3.5 point reads through parts: latency, slices and space

This report covers the measurements of card T1.3.5 (docs/tasks/phase-1.md):

- the point-read latency by depth for each layout (gate 5);
- the 1 ms slice gate (gate 6);
- what format 5 costs in space and in write amplification.

It also records two decisions on checks that stay on the read path, how the tests were sized for Miri, and what the review of the lookup changed.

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
  - On 2026-12-29 the Mac ran on battery and slept from 00:20 to 02:55 EST. By `pmset -g log` no run reported here fell in a sleep: the run on 4319bebb ended at 00:14, and the runs on 6c0ef0cd ran from 03:12 to 03:35.
- **Code.** The latency tables, the 1,024-column runs, the review's slice runs and the model test are on 6c0ef0cd, the branch after the review. Other product code is 736df6fa unless stated. The slow-slice printing is from 4c144df1, and changes no product code.
- **Old copy.** "The old copy" is 19501f9b, the branch before the reader's new checks. It has the same slice printing, patched in.

These are development-machine numbers. They are interim: the latency gate asks for real hardware and stays open.

## Point-read latency (gate 5)

`lookup_latency.rs` builds a tree of 7 parts, part p at level p, each of 20,000 rows of 20 columns of 16 bytes plus `_ts`. A lookup of a key at depth d passes the filters of the parts above it and reads the part at level d. Each line is 1,000 lookups, timed from the lookup's start to its end.

The block cache is in one of four states:

- **cold:** empty;
- **warm:** every part's header, filter, key index and ordinal index blocks, and the data blocks of its key chunks: what document 01 section 4 expects cached;
- **warm, key chunk not cached:** warm, less the data blocks of the key chunks;
- **all cached:** every block of every part.

The table is the third of three runs on 6c0ef0cd, at normal priority, between 03:18 and 03:23 EST on 2026-12-29, at a load of 2.0 to 2.3. The last two columns give the medians of the first two runs (loads 3.0 to 2.0), so the third is not the best of three.

| Layout | Cache | Depth | Reads a lookup | Median µs | p99 µs | p99.9 µs | Median, run 1 | Median, run 2 |
|---|---|---|---|---|---|---|---|---|
| Row | cold | 0 | 5.00 | 1065.0 | 1163.3 | 1261.6 | 1024.0 | 1024.0 |
| Row | cold | 1 | 6.01 | 1556.5 | 36175.9 | 39170.1 | 1556.5 | 1392.6 |
| Row | cold | 2 | 7.05 | 1490.9 | 2261.0 | 4784.1 | 1687.6 | 1687.6 |
| Row | cold | 3 | 8.06 | 1818.6 | 2457.6 | 2654.2 | 1851.4 | 1884.2 |
| Row | cold | 4 | 9.10 | 1949.7 | 2654.2 | 2785.3 | 2195.5 | 2195.5 |
| Row | cold | 5 | 10.12 | 2326.5 | 3178.5 | 3309.6 | 1523.7 | 2015.2 |
| Row | cold | 6 | 11.20 | 2588.7 | 3571.7 | 6094.8 | 1163.3 | 1916.9 |
| Row | warm | 0 | 1.00 | 215.0 | 282.6 | 299.0 | 157.7 | 266.2 |
| Row | warm | 1 | 0.99 | 247.8 | 290.8 | 307.2 | 153.6 | 227.3 |
| Row | warm | 2 | 0.99 | 239.6 | 323.6 | 405.5 | 178.2 | 215.0 |
| Row | warm | 3 | 1.00 | 256.0 | 307.2 | 356.4 | 239.6 | 202.8 |
| Row | warm | 4 | 0.99 | 231.4 | 315.4 | 348.2 | 239.6 | 194.6 |
| Row | warm | 5 | 0.99 | 247.8 | 323.6 | 1196.0 | 243.7 | 210.9 |
| Row | warm | 6 | 0.99 | 231.4 | 323.6 | 430.1 | 256.0 | 231.4 |
| Row | warm, key chunk not cached | 0 | 2.00 | 487.4 | 548.9 | 712.7 | 323.6 | 454.7 |
| Row | warm, key chunk not cached | 1 | 2.00 | 512.0 | 598.0 | 809.2 | 340.0 | 421.9 |
| Row | warm, key chunk not cached | 2 | 2.02 | 446.5 | 647.2 | 794.6 | 356.4 | 446.5 |
| Row | warm, key chunk not cached | 3 | 2.02 | 479.2 | 745.5 | 827.4 | 512.0 | 503.8 |
| Row | warm, key chunk not cached | 4 | 2.04 | 495.6 | 778.2 | 811.0 | 454.7 | 495.6 |
| Row | warm, key chunk not cached | 5 | 2.04 | 446.5 | 761.9 | 1065.0 | 462.8 | 454.7 |
| Row | warm, key chunk not cached | 6 | 2.06 | 495.6 | 794.6 | 843.8 | 471.0 | 487.4 |
| Row | all cached | 0 | 0.00 | 11.6 | 17.2 | 17.6 | 6.1 | 15.2 |
| Row | all cached | 1 | 0.00 | 9.9 | 15.2 | 21.2 | 6.2 | 11.1 |
| Row | all cached | 2 | 0.00 | 8.6 | 16.3 | 20.2 | 6.5 | 9.3 |
| Row | all cached | 3 | 0.00 | 7.7 | 15.5 | 19.2 | 6.3 | 8.3 |
| Row | all cached | 4 | 0.00 | 7.1 | 13.2 | 16.6 | 6.5 | 7.7 |
| Row | all cached | 5 | 0.00 | 6.7 | 15.0 | 19.2 | 6.5 | 7.0 |
| Row | all cached | 6 | 0.00 | 6.5 | 13.4 | 15.2 | 6.5 | 6.6 |
| Columnar | cold | 0 | 24.00 | 6225.9 | 12451.8 | 140509.2 | 5439.5 | 6488.1 |
| Columnar | cold | 1 | 25.01 | 6750.2 | 8781.8 | 12714.0 | 5439.5 | 6750.2 |
| Columnar | cold | 2 | 26.05 | 7012.4 | 9568.3 | 13500.4 | 5832.7 | 6225.9 |
| Columnar | cold | 3 | 27.06 | 7274.5 | 9830.4 | 13238.3 | 5570.6 | 7012.4 |
| Columnar | cold | 4 | 28.10 | 7536.6 | 9568.3 | 15597.6 | 5701.6 | 6619.1 |
| Columnar | cold | 5 | 29.12 | 7012.4 | 9830.4 | 13762.6 | 6225.9 | 6488.1 |
| Columnar | cold | 6 | 30.20 | 7143.4 | 10092.5 | 15335.4 | 7274.5 | 7929.9 |
| Columnar | warm | 0 | 20.00 | 4784.1 | 7143.4 | 11141.1 | 4653.1 | 4522.0 |
| Columnar | warm | 1 | 20.00 | 5439.5 | 7143.4 | 10092.5 | 5439.5 | 4522.0 |
| Columnar | warm | 2 | 20.00 | 4915.2 | 7798.8 | 10354.7 | 4784.1 | 4784.1 |
| Columnar | warm | 3 | 20.00 | 5439.5 | 7274.5 | 12714.0 | 5570.6 | 5308.4 |
| Columnar | warm | 4 | 20.00 | 5046.3 | 7012.4 | 9568.3 | 5570.6 | 4784.1 |
| Columnar | warm | 5 | 20.00 | 5439.5 | 7274.5 | 9568.3 | 5439.5 | 5570.6 |
| Columnar | warm | 6 | 20.00 | 5570.6 | 7667.7 | 10616.8 | 5308.4 | 5570.6 |
| Columnar | warm, key chunk not cached | 0 | 21.00 | 5439.5 | 21233.7 | 30146.6 | 5439.5 | 4784.1 |
| Columnar | warm, key chunk not cached | 1 | 21.00 | 4784.1 | 6488.1 | 11665.4 | 4915.2 | 5308.4 |
| Columnar | warm, key chunk not cached | 2 | 21.02 | 4653.1 | 5832.7 | 6619.1 | 4915.2 | 5701.6 |
| Columnar | warm, key chunk not cached | 3 | 21.02 | 4784.1 | 5701.6 | 8519.7 | 5963.8 | 5832.7 |
| Columnar | warm, key chunk not cached | 4 | 21.04 | 5046.3 | 6881.3 | 7929.9 | 5308.4 | 4784.1 |
| Columnar | warm, key chunk not cached | 5 | 21.04 | 5832.7 | 8192.0 | 11141.1 | 5832.7 | 5439.5 |
| Columnar | warm, key chunk not cached | 6 | 21.06 | 5832.7 | 10879.0 | 124780.5 | 5963.8 | 5832.7 |
| Columnar | all cached | 0 | 0.00 | 85.0 | 282.6 | 331.8 | 87.0 | 87.0 |
| Columnar | all cached | 1 | 0.00 | 68.6 | 78.8 | 89.1 | 70.7 | 70.7 |
| Columnar | all cached | 2 | 0.00 | 68.6 | 78.8 | 87.0 | 70.7 | 70.7 |
| Columnar | all cached | 3 | 0.00 | 68.6 | 80.9 | 85.0 | 72.7 | 70.7 |
| Columnar | all cached | 4 | 0.00 | 68.6 | 78.8 | 82.9 | 70.7 | 70.7 |
| Columnar | all cached | 5 | 0.00 | 68.6 | 82.9 | 89.1 | 72.7 | 70.7 |
| Columnar | all cached | 6 | 0.00 | 68.6 | 80.9 | 87.0 | 74.8 | 70.7 |

"Cold" means the block cache is empty, not the lookup. The test reuses one lookup, and since 2137fb3b its header slots are taken in turn, so the headers of the parts a key passed stay decoded from earlier lookups. Before the review a cold key read every part's header again: on 736df6fa a cold Row lookup read 5, 8, 10 and up to 18.2 blocks at depths 0, 1, 2 and 6, against 5, 6, 7 and up to 11.2 now.

What the "cold" lines can and cannot show:

- **A cold read is a real read.** A block the cache misses is read with `pread` from a data file opened with `F_NOCACHE`, through the portable I/O backend.
- **`F_NOCACHE` is a hint.** macOS may still serve a block from its page cache, so some cold reads may never reach the drive. The cold lines are therefore a lower bound on a read from the device.
- **The portable backend runs one read at a time.** A lookup submits its reads together, but this backend carries them out one after another, in submission order. So a columnar lookup's 20 reads, one a column, run in sequence, which explains most of the columnar times. The io_uring backend, which serves them in parallel, is not on this machine.
- **The backend is not for measurement.** Its own documentation says it is never benchmarked. The gate's numbers need Linux, io_uring and real hardware.

Reads a lookup, against the read-counter gate:

- Row, warm: 0.99 to 1.00 reads, the hit's data block.
- Columnar, warm: 20.00 reads, one a column.
- Without the key chunk cached, both pay one more read: 2.00 to 2.06 for Row, 21.00 to 21.06 for Columnar.
- Cold, each level the lookup passes adds about 1 read, the part's filter line, with its header still decoded (see above).

### 1,024 columns

The review asked whether a wide table keeps a lookup's slices under 1 ms. The same test, with `GRANITE_COLUMNS=1024`, builds 7 parts of 2,000 rows each and runs 200 lookups a line, warm and all cached. The table is the third of three runs on 6c0ef0cd, between 03:13 and 03:16 EST on 2026-12-29, at a load of 3.0 to 4.2. The last column is the one run on 4319bebb, the branch before the review, at 00:12 EST, at a load of 7.2 falling to 4.9.

| Layout | Cache | Depth | Reads a lookup | Median µs | p99 µs | p99.9 µs | Median, run 1 | Median, run 2 | Median, 4319bebb |
|---|---|---|---|---|---|---|---|---|---|
| Row | warm | 0 | 1.00 | 235.5 | 495.6 | 1528.5 | 235.5 | 235.5 | 11403.3 |
| Row | warm | 1 | 0.99 | 235.5 | 282.6 | 282.7 | 243.7 | 243.7 | 11141.1 |
| Row | warm | 2 | 1.00 | 239.6 | 299.0 | 1207.7 | 243.7 | 231.4 | 11141.1 |
| Row | warm | 3 | 1.00 | 235.5 | 282.6 | 347.9 | 239.6 | 239.6 | 11403.3 |
| Row | warm | 4 | 1.00 | 239.6 | 282.6 | 294.5 | 239.6 | 227.3 | 11403.3 |
| Row | warm | 5 | 0.99 | 231.4 | 256.0 | 271.8 | 239.6 | 235.5 | 11403.3 |
| Row | warm | 6 | 0.99 | 235.5 | 1359.9 | 1405.5 | 239.6 | 235.5 | 11403.3 |
| Row | all cached | 0 | 0.00 | 48.6 | 68.6 | 79.8 | 50.7 | 49.7 | 11141.1 |
| Row | all cached | 1 | 0.00 | 48.6 | 93.2 | 161.6 | 49.7 | 49.7 | 11141.1 |
| Row | all cached | 2 | 0.00 | 49.7 | 63.0 | 66.1 | 49.7 | 49.7 | 10879.0 |
| Row | all cached | 3 | 0.00 | 51.7 | 63.0 | 65.1 | 49.7 | 49.7 | 11141.1 |
| Row | all cached | 4 | 0.00 | 49.7 | 63.0 | 111.4 | 49.7 | 50.7 | 11141.1 |
| Row | all cached | 5 | 0.00 | 51.7 | 65.0 | 68.1 | 49.7 | 50.7 | 11141.1 |
| Row | all cached | 6 | 0.00 | 50.7 | 58.9 | 63.4 | 50.7 | 50.7 | 11141.1 |
| Columnar | warm | 0 | 256.00 | 47710.2 | 68157.4 | 530747.6 | 49807.4 | 46661.6 | 39321.6 |
| Columnar | warm | 1 | 256.00 | 47710.2 | 57147.4 | 117994.1 | 48758.8 | 41418.8 | 47710.2 |
| Columnar | warm | 2 | 256.00 | 45613.1 | 89129.0 | 107632.8 | 47710.2 | 45613.1 | 45613.1 |
| Columnar | warm | 3 | 256.00 | 48758.8 | 50855.9 | 54468.8 | 47710.2 | 46661.6 | 46661.6 |
| Columnar | warm | 4 | 256.00 | 49807.4 | 52953.1 | 53513.2 | 47710.2 | 47710.2 | 45613.1 |
| Columnar | warm | 5 | 256.00 | 48758.8 | 52953.1 | 56692.6 | 47710.2 | 48758.8 | 46661.6 |
| Columnar | warm | 6 | 256.00 | 49807.4 | 57147.4 | 71317.8 | 48758.8 | 50855.9 | 45613.1 |
| Columnar | all cached | 0 | 0.00 | 2015.2 | 2261.0 | 2321.0 | 2015.2 | 2015.2 | 2588.7 |
| Columnar | all cached | 1 | 0.00 | 2015.2 | 2048.0 | 2180.7 | 2015.2 | 1982.5 | 2654.2 |
| Columnar | all cached | 2 | 0.00 | 2015.2 | 2080.8 | 2182.1 | 2015.2 | 1982.5 | 2654.2 |
| Columnar | all cached | 3 | 0.00 | 2015.2 | 2326.5 | 2502.2 | 2015.2 | 2015.2 | 2588.7 |
| Columnar | all cached | 4 | 0.00 | 2015.2 | 2048.0 | 2114.6 | 2015.2 | 1982.5 | 2588.7 |
| Columnar | all cached | 5 | 0.00 | 2015.2 | 2048.0 | 2118.3 | 2048.0 | 1982.5 | 2588.7 |
| Columnar | all cached | 6 | 0.00 | 2015.2 | 2255.4 | 2255.4 | 2015.2 | 1982.5 | 2654.2 |

- **On 4319bebb a Row lookup of 1,024 columns took about 11 ms, all of it in one slice.** Finding a key's columns cost a pass over the chunk for each column. Of its 553,193 slices, 4,217 ran 1 ms or more, 2,801 of them 10 ms or more, the longest 33.8 ms. One fell in nearly every Row lookup.
- **Since 2cc963d0 a key's columns are found in one pass over its chunk.** A Row lookup is down to 0.24 ms warm and 0.05 ms all cached. Since 32f0905c a step also takes at most 16 data blocks, and a key goes on at its next group in the next step.
- **Columnar, warm, reads 256 blocks a lookup**, four columns' chunks to a block. The portable backend reads them one after another, so the 45 to 50 ms is that backend's sequence of 256 reads, about as on 4319bebb.
- **A flush step stays under 1 ms at 1,024 columns:** the longest was 0.23 ms for Row and 0.57 ms for Columnar, at a different part and step in each run. For information only: the latency test prints each flush's longest step since 653ad324.

## Read counters and batches (gates 2 to 4)

These gates are counters in unit tests of `crates/lsm/src/lookup.rs`. All passed in the full check on f02621f9, and under Miri on 736df6fa.

- `a_hit_reads_one_block_a_group_with_indexes_and_key_chunks_cached`, for a `row` part (one group) and a `columnar` one (3 groups), at each level:
  - with the filters, indexes and key chunks cached: one round, one submission, one read a group;
  - with the key chunk not cached: a round of one read, then the round of the groups.
- `a_key_above_every_part_reads_nothing_and_probes_no_filter`: an insert of a time-ordered key newer than every part's range does 0 reads and 0 filter probes.
- `a_batch_of_1000_lookups_takes_the_rounds_of_its_slowest_key`: 1,000 cold keys in 7 parts take 9 submissions and 35 reads of 35 blocks. A single key of the batch, alone, takes 23 rounds. With a cache of 8 blocks, the batch takes 15 submissions and 85 reads.
- In the simulator, `the_slices_of_point_reads` reads 25 batches of 1,000 keys of the worst-case workload in 245 submissions, 27,557 reads in all, about 9.8 submissions a batch, on 6c0ef0cd (264 and 27,633 on 736df6fa).
- `a_key_of_many_groups_reads_its_missing_block_in_one_submission`: a key of a columnar part whose groups' blocks are more than a step takes, some cached and one not, takes several steps and exactly one submission.
- `keys_that_share_blocks_do_not_hold_the_pass`: 2 and 3 neighbouring keys of a columnar part with 15, 16, 17 and 32 columns, cold, with only the key chunk's block cached, and with the index blocks let go between rounds. On 3f32e796 and 4319bebb a key whose blocks another key had asked for held the pass, and the caller stepped forever (6c0ef0cd). The helper that drives a lookup's rounds now fails a round that takes more steps than a bound on its work.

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

### The review's runs

The review reopened the gate: a wide table had not been measured. On 4319bebb, with 1,024 columns, nearly every Row lookup had a slice of about 11 ms (see "1,024 columns" above), the same piece of work at every index, which is what the rule calls slow by itself. The runs on 6c0ef0cd, at normal priority, one at a time, between 03:12 and 03:24 EST on 2026-12-29, at a load of 1.9 to 4.2:

| Test | Runs | Slices a run | Slices of 1 ms or more, by run | An index slow in two runs | A run with none |
|---|---|---|---|---|---|
| latency, 1,024 columns | 3 | 729,018 | 17 (15 of them between indexes 489305 and 489881, a burst of 10 to 42.7 ms), 0, 1 (2.2 ms) | none | run 2, its longest 0.6 ms |
| latency, 20 columns | 3 | 854,602 | 26, 31, 45, the longest 13.6 ms | none | no |
| point-read slices | 5 | 51,695 | 0 in each, the longest 0.047 ms | none | all five |

- (a) holds in each test: no index of 1 ms or more occurs in two runs, and none lies within 5 of one in another run.
- (b) holds for the 1,024-column runs and the point-read test. The 20-column latency test had no clean run, as before.
- The tests have fewer slices than on 736df6fa: 854,602 against 966,795 in the latency test, 51,695 against 52,361 in the point-read test. The review's commits change the steps and reads a lookup takes; within one code the count is the same in every run, as the rule needs.
- The compaction steps were not run again: no product code of compaction or flush changed since 736df6fa. The reader's shared search of a key index block (af1eff2f) is covered by the scan tests.

The gate is met on 6c0ef0cd too.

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
   - Since 2137fb3b the header slots are taken in turn, so a header decoded stays until every other slot has been used. A lookup with at least as many header slots as the parts it enters decodes each header once, and a lookup reused for the next batch finds them still decoded: neither a warm lookup nor, in the latency test, a cold one pays it. A lookup with fewer header slots than parts pays it again on each part: about 7 × 2.5 µs, about 9% of the Row warm median of 194.6 µs on 736df6fa.
   - The caller chooses the number of slots, and no caller outside tests exists yet.
   - These timings were taken under a load of 33 to 52.
2. **The chunk checksum on every load.** Document 01 requires each chunk to be checked against its entry's checksum before it is decoded, so a chunk is checked again on every load, even from a block already verified as a whole: 56% of the relocate test's samples, a figure from a debug build.

## What the review changed

The review of the lookup found these, each fixed in its own commit, with a test:

- A key's columns were found with a pass over its chunk for each column, about 11 ms a lookup at 1,024 columns. One pass now finds them all (2cc963d0).
- A step had no bound on the data blocks a key took from the cache. It now takes at most 16, and a key cut off goes on at its group in the same round, also when one of its blocks is already asked for (32f0905c).
- Header slots were taken lowest first. They are now taken in turn (2137fb3b).
- A dead branch went, and a lookup checks that the tree's part rows match its own (3e4a2709).
- A scan and a lookup share the search of a key index block, and a test reads a second key index block (af1eff2f). A lookup is tested on a clipped part (46491fcb). `granite inspect part` names the format only for a header that decodes (3f32e796).
- Two keys whose blocks are shared, in a part of 16 or more groups: the second found the blocks asked for by the first, spent the step's work and held the pass, so the round's reads never went out. A visit now moves a key on or passes it (6c0ef0cd). The hang was older than the review's commits, and no test had two keys and 16 groups together.

## Miri

Format 5 costs more per row to encode and check. Under Miri, the lsm crate's tests took 1,620 s on this Mac against 446 s on 70a8078c, about 38 minutes on CI against its 30-minute limit. The fixed cost of a part is under 1%: a flushed part's test takes 1.5, 2.6 and 16.1 on Miri's clock at 1, 10 and 100 rows. This is seen under Miri only, and says nothing of a native build.

- The slowest tests run fewer rows under Miri, the fewest that still give each test the structure it checks (89abc68a). The tree tests' row helper builds its schema once (c2672f94).
- That brings the run to about 1,080 s here, about 25 minutes on CI. CI's limit for the job is now 45 minutes (93f6617a); the job is not a required check.
- One lsm test is ignored under Miri: `a_lookup_searches_a_second_key_index_block`, which needs about 15,200 keys of 528 bytes to fill a second key index block. It runs natively only, as the review asked. Every other lsm test runs under Miri.
- **The review's tests under real Miri on 6c0ef0cd:** the lookup tests and the clipped-part test passed with no undefined behaviour, 8 tests in 1,183 s on Miri's clock, run beside five processes of the model test. The two new tests take most of it: `a_key_of_many_groups_reads_its_missing_block_in_one_submission` 347 s and `keys_that_share_blocks_do_not_hold_the_pass` 346 s. That clock runs about twice as fast as the wall, 3,264 s on it to the 1,620 s above, so they add about 350 s here: the lsm job takes about 1,430 s here, about 33 minutes on CI by the ratio above, against its 45-minute limit.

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
- **On 6c0ef0cd:** 1,000 cases of 1,000 ops of the lookup model test passed (release, 10 processes of 100 cases, 75 to 97 s each). 264 cases drew a wide table of 16 to 40 columns, in the row or the columnar layout; a third of the batches are runs of neighbouring keys, and the cache is 8, 16 or 248 blocks. The full check was not run again on 6c0ef0cd.
- **On 736df6fa:**
  - 1,000 cases of 1,000 ops of the lookup model test: every point read matched the model, for present and absent keys, across flushes and compactions (release, nice 19, 10 processes of 100 cases).
  - All lsm tests under real Miri: 65 passed, with no undefined behaviour.
