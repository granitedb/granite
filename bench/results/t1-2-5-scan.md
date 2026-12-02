# T1.2.5 range scans: evidence

Commits 66bb3e4 (`granite_lsm::scan`) and the follow-up that adds the expiry check at read completion; the model test and the 10,000,000-row measurement ran on 66bb3e4, before that check, which only drops reads that complete after a checkpoint started and none does in those runs. The machine is an Apple M4 Pro laptop with 24 GiB of memory, shared with other work (load average 10 to 21). That is laptop evidence, not real hardware.

## Design

- `Scan::start` pins a snapshot:
  - the parts whose key range meets the scan's range and whose timestamps meet its time range;
  - a copy of the memtables' rows in its range, into a buffer of twice a memtable's capacity allocated by `Scan::new`. A row takes fewer bytes there than in an arena, so the copy always fits and a start never allocates for it.
- `Scan::step` merges the sources k ways, the newest first on equal keys: the memtables, the level-0 parts newest first, then one source per deeper level. A step returns one row or one block to read.
- One snapshot per checkpoint interval. Blocks that a compaction releases are reused only after the next checkpoint is durable. The scan checks twice whether a checkpoint has started since its pin (`Manifest::checkpoints` changed):
  - `Scan::step` returns `Step::Expired` instead of asking for a block;
  - `Scan::read` drops the bytes of a read that completes after that and returns the typed `Expired`. A read issued before the checkpoint can complete after it is durable and after a write to the reused block. `Scan::expired` tells a caller that a checksum failure on such a read is not damage.
- The caller starts again after the last key it got and receives every later row once.
- Why not hold released blocks back for open scans: that would make the free set depend on which scans ran on a replica, and the grids would no longer be byte-identical.

## Gates

### 1. Model test against `BTreeMap`, with flushes and compactions during the scan

Test: `crates/sim/tests/scan.rs::model_test_scans_across_flushes_and_compactions_give_the_model`, seed `0x5ca70125`.

What it does:
- 1,000 cases of 1,000 ops on two trees: beats every 4 ops, parts of 4 rows, a checkpoint every 64 ops.
- A scan of a random range (each bound absent, inclusive or exclusive) starts after a random eighth of the ops.
- Every open scan runs 0 to 8 steps after each op.
- Each scan must return exactly the model's rows in its range when it started, in order.
- An expired scan must have returned a prefix of those rows so far. It resumes after its last key, and the rest must match the model at the resume.

Run on 66bb3e4 as 10 chunks of 100 cases in parallel, in a release build:

```
GRANITE_CASES=<100 c>,100 cargo test --release --locked -p granite-sim --test scan model_test -- --nocapture   # c = 0..9
```

Every chunk passed. Summed over the 1,000 cases:
- 120,252 scans returned 6,652,411 rows;
- 81,190 scans ran across a flush and 83,464 across a compaction install;
- scans stayed open up to 136 ops;
- 49,862 expired at a checkpoint and resumed.

One chunk's output:

```
100 cases of 1000 ops: 12120 scans, 670336 rows; 8153 across a flush, 8377 across a compaction install, open up to 136 ops; 5014 expired at a checkpoint and resumed
test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 37.09s
```

A smaller version runs in `crates/lsm` (`scans_across_flushes_and_compactions_give_the_model_at_their_start`: 20 cases of 400 ops natively, 1 case of 40 under Miri).

### 2. A scan pinned before a compaction keeps the pre-compaction view, and its blocks are not reused until it ends

Test: `crates/lsm/src/scan.rs::a_scan_pinned_before_a_compaction_keeps_its_view_and_blocks`.
- Two scans are pinned while a compaction is in progress.
- The compaction installs (a pinned part leaves the manifest) and more overwrites are flushed.
- The first scan returns the model as it was at the pin, and every block it read is still acquired in the free set.
- After a checkpoint is durable, some of those blocks are free, and the second scan, still open, returns `Expired` without asking for another block.

How "not reused until it ends" is shown, with `Expired` counted as an end:
- A part in the snapshot is live at the pin, so its blocks are released after the pin. They become reusable only when a checkpoint started after the release is durable, which is after the scan's epoch changed.
- Until then the scan ends normally. The first scan reached `End` with every block it read still acquired.
- Once the epoch changed, no step asks for a block. The second scan returned `Expired` with its count of blocks asked for unchanged.
- A read already in flight returns no bytes. Test `an_expired_scan_resumes_after_its_last_key_with_each_row_once`: a read issued before a checkpoint, completed after it is durable, gives `Err(Expired)`, and the next step returns `Expired`.
- So no scan returns bytes of a block after it may have been reused.

The same test resumes the scan after its last key: the rows of both scans together are in strict key order, each key once, the first part matching the model at the pin and the rest the model at the resume.

### 3. Empty ranges, single-key ranges, ranges before the first key and after the last key

Test: `crates/lsm/src/scan.rs::edge_ranges_give_the_model`. It runs 13 ranges over a part, an overlapping newer part and the memtable, and compares each with the model:
- the whole range;
- four empty ranges (inverted, and one key with an excluded bound);
- a single key that is present and one that is absent;
- four ranges before the first key or after the last;
- the first key and the last key.

It also checks that a time range selects the memtable alone.

### 4. A part whose key range does not meet the scan range is never opened (counter)

Test: `crates/lsm/src/scan.rs::parts_outside_the_ranges_are_never_opened`.
- Three level-0 parts hold keys 0 to 9, 100 to 109 and 200 to 209. A scan of 103 to 150 reads one part header, and `Scan::opened()` is 1.
- A time range that only the first part meets opens only that part.

### 5. Zero heap allocations per row after creation

Test: `crates/lsm/tests/no_allocation.rs::a_scan_allocates_nothing_per_row`. It uses the counting allocator of the io tests.
- A scan over two parts, the frozen memtable and the mutable memtable returns 4,996 rows with 0 allocations between `start` and `End`.
- Each row's newest value is checked.

### 6. A scan yields within 1 ms; a 10,000,000-row scan never takes a loop iteration over 5 ms on real hardware

The structural bound:
- A step compares at most 10 sources (the memtables, 3 level-0 parts, levels 1 to 6), then returns one row or one block request.
- `Scan::read` skips at most one data block's rows below the range.
- `Scan::start` copies the memtables' rows in the range. That is the one step whose length grows with the memtables, and it is marked as a shortcut in the code.

Laptop measurement, `crates/sim/tests/scan.rs::the_steps_of_a_10_000_000_row_scan`:

```
cargo test --release --locked -p granite-sim --test scan the_steps -- --ignored --nocapture
10000000 rows in 58848 ops, parts per level [2, 8, 65, 512, 1251, 0, 0], 2 s
10000000 rows in 10005514 steps, 0.94 s, 1838 parts opened; start 68708 ns; the scan's step: p50 42 ns, p99.9 124 ns, max 33209 ns, 0 of 1 ms or more; with the simulated read: p50 82 ns, p99.9 209 ns, max 80709 ns
```

No step took 1 ms or more. The longest was 33 µs, or 81 µs with the simulated disk's read. The start, which copied a memtable of about 5,400 rows of 32 bytes, took 69 µs. The test asserts that no step reaches 1 ms.

The gate stays open: it asks for real hardware.

## Injected bugs

The patches are in `bench/results/t1-2-5-bugs/`. Each was applied to the follow-up commit and failed as shown, then reverted.

- `older.patch`: on equal keys the oldest source wins and the newer rows are not skipped. Four scan tests fail, for example edge ranges, `(Unbounded, Unbounded)`: rows of key 20 appear twice, `[1, 1]` before `[2, 2, 2]`.
- `no-expiry.patch`: steps do not expire. The pinned-scan test fails: "no block asked for once expired", `left: 2`, `right: 1`.
- `no-read-expiry.patch`: a read completing after a checkpoint started keeps its bytes. The resume test fails: `left: Ok(())`, `right: Err(Expired)`.
- `no-pruning.patch`: every part of a level is pinned. The counter test fails: "one part meets the keys", `left: 3`, `right: 1`.
- `allocation.patch`: one allocation per row. The allocation test fails: "allocations during a scan of 4996 rows", `left: 4996`, `right: 0`.

## Miri

The CI job ran every granite-lsm test in 24 min 24 s of its 30 minutes. Miri is not installed here, so the cost was estimated with a proxy: a native debug build with `--cfg miri`. Its time per test tracks the CI Miri times within a factor of 2, at 20,000 to 35,000 Miri seconds per native second:

```
RUSTFLAGS="--cfg miri" RUSTC_BOOTSTRAP=1 cargo test --locked -p granite-lsm --target-dir target/miri-proxy -- --test-threads=1 -Z unstable-options --report-time
```

What dominated was work done byte by byte over 128 KiB blocks: the checksum the tests compute for references, and the zero checks of part and manifest blocks. Changes, with native sizes unchanged:
- The tree tests' block references use the first 16 bytes and the length as a stand-in checksum under Miri. The tree checks no checksum.
- `part::header`, `part::rows` and the manifest loader check zero bytes with one slice comparison (`part::zero`) instead of a loop over bytes.
- `a_key_lookup_inspects_one_part_per_level_below_0` uses 100 parts and 50 lookups under Miri (was 350 and 200).
- `the_log_stays_under_its_bound_over_1_000_000_changes` uses 1,000 changes with a checkpoint every 20 under Miri (was 4,000 and 40).

Proxy, unit tests: 48 ms before, 18 ms after, including the 5 new scan tests at about 1 ms each. Estimated Miri time of the job: about 14 minutes, down from 24.4. That is an estimate from the proxy, not a Miri run.
