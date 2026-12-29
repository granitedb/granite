//! The gates of T1.2.4, compaction, that need a disk or many ops: the model
//! test; byte-identical data files at every checkpoint, under different
//! latencies and read loads; no level past its bound under the worst-case
//! workload, with the write amplification; and the slices of compaction,
//! measured. The seed gate is the `compaction` scenario of the seed runner
//! (`granite_sim::compaction`).
//!
//! The full runs, in a release build:
//! `GRANITE_FULL=1 cargo test --release --locked -p granite-sim --test compaction -- --nocapture`
//! runs the model test and the byte identity at their gate sizes;
//! `GRANITE_WORKLOADS=<first>,<count>` runs part of the 100 workloads, and
//! `GRANITE_OPS=<n>` and `GRANITE_CASES=<n>` run them, and the model test,
//! at other sizes.
//! The worst case and the slices of compaction and of point reads are
//! ignored by default:
//! `cargo test --release --locked -p granite-sim --test compaction -- --ignored --nocapture`,
//! with `GRANITE_OPS=<n>` for fewer than 10,000,000 ops.

use std::time::Instant;

use granite_base::constants::FORMAT;
use granite_io::histogram::Histogram;
use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_io::metrics::SLICE;
use granite_lsm::compaction::{Io, parts_bound};
use granite_lsm::lookup::{self, Lookup};
use granite_lsm::manifest::{KEY_SIZE_MAX, LEVELS, Manifest};
use granite_sim::Faults;
use granite_sim::compaction::{INTERVAL, KEYS, SHAPE, rows};
use granite_sim::flush::{CAPACITY, Reader, Rows, Shape, Shard, TREES, VALUE_MAX, model_range};
use granite_sim::manifest::{PARTS_MAX, Store, draw};
use granite_storage::cache::Cache;
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE};

fn full() -> bool {
    std::env::var_os("GRANITE_FULL").is_some()
}

fn env(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .map(|v| v.parse().expect("a number"))
}

/// Model test: 1,000 cases (2 without `GRANITE_FULL`) of 1,000 ops of the
/// `compaction` scenario's workload, without crashes, against a `BTreeMap`
/// per tree. After every beat, and after a quarter of the other ops, while
/// compactions are in progress, every key of the model, keys it lacks, the
/// whole range and 16 random ranges are read through the memtables and the
/// parts on the disk and compared with the model.
#[test]
fn model_test_reads_through_compactions_give_the_model() {
    let seed = 0xc0_4ac7;
    println!("model test seed {seed:#x}");
    let cases = env("GRANITE_CASES").unwrap_or(if full() { 1_000 } else { 2 });
    let pool = MessagePool::new(20);
    let (mut checks, mut reads, mut deepest, mut installed) = (0u64, 0u64, 0, 0u64);
    for case in 0..cases {
        let seed = seed ^ (case << 32);
        let long = case % 2 == 0;
        let mut shard = Shard::with(
            Store::new(seed, Faults::default(), &pool),
            Manifest::new(PARTS_MAX),
            &pool,
            SHAPE,
        );
        let mut models = vec![Rows::new(); TREES as usize];
        let mut reader = Reader::default();
        let mut random = draw(seed, u64::MAX);
        for op in 1..=1_000 {
            let rows = rows(seed, op, long);
            let compacting = shard.trees.iter().any(|t| t.compacting());
            shard.apply(seed, op, &rows).unwrap();
            installed += u64::from(compacting && op.is_multiple_of(INTERVAL / 2));
            for (t, key, value) in rows {
                models[t].insert(key, value);
            }
            if !op.is_multiple_of(INTERVAL / 2) && !random.next_u64().is_multiple_of(4) {
                continue;
            }
            checks += 1;
            for (t, model) in models.iter().enumerate() {
                for k in 0..KEYS + 4 {
                    let key = k.to_be_bytes();
                    let got = reader.get(&mut shard, t, &key);
                    let expected = model.get(&key[..]).map(Vec::as_slice);
                    assert!(got == expected, "case {case} op {op} tree {t} key {k}");
                    reads += 1;
                }
                let whole = reader.range(&mut shard, t, &[], &[0xff; 9]);
                assert!(
                    whole == model_range(model, &[], &[0xff; 9]),
                    "case {case} op {op} tree {t}: the whole range"
                );
                for _ in 0..16 {
                    let [a, b] = [0, 1].map(|_| (random.next_u64() % (KEYS + 2)).to_be_bytes());
                    let (min, max) = (a.min(b), a.max(b));
                    let got = reader.range(&mut shard, t, &min, &max);
                    assert!(
                        got == model_range(model, &min, &max),
                        "case {case} op {op} tree {t}: range {min:?} to {max:?}"
                    );
                }
            }
        }
        deepest = deepest.max(shard.manifest.parts().map(|p| p.level).max().unwrap_or(0));
    }
    assert!(deepest >= 2, "the trees reach level 2");
    println!(
        "{cases} cases of 1000 ops: {checks} checks, {reads} key reads, \
         {installed} half intervals with compactions, deepest level {deepest}"
    );
}

/// The production intervals, parts of 64 rows.
const IDENTITY: Shape = Shape {
    interval: FORMAT.compaction_interval_ops,
    capacity: CAPACITY,
    checkpoint: FORMAT.checkpoint_interval_ops,
    rows_max: 64,
    compact: true,
};

/// The identity test's grid: two growth steps. Its parts of at most 64
/// small rows take 5 blocks each in format 5, against 2 before, so one step
/// no longer holds its live parts and the blocks waiting for a checkpoint.
const IDENTITY_GRID: u64 = 2 * FORMAT.grid_growth_step;

/// The rows of op `op` of workload `workload`: up to 2 per tree, keys
/// drawn uniformly from 20,000, values of up to 64, 500 or 4,000 bytes as
/// the workload says, each beginning with the op.
fn workload_rows(workload: u64, op: u64) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
    let mut random = draw(workload ^ 0x1d3e_7a11, op);
    let value_max = [64, 500, 4_000][(workload % 3) as usize];
    let mut rows = Vec::new();
    for tree in 0..TREES as usize {
        for _ in 0..random.next_u64() % 3 {
            let key = (random.next_u64() % 20_000).to_be_bytes().to_vec();
            let mut value = op.to_le_bytes().to_vec();
            value.resize(8 + (random.next_u64() % value_max) as usize, op as u8);
            rows.push((tree, key, value));
        }
    }
    rows
}

/// Runs `ops` ops of `workload` on a fresh disk, with `latency` (in
/// millionths of the disk's operations) and `reads` reads of random part
/// headers after each op, and returns the whole-file hash at every
/// checkpoint, the blocks written and the fewest blocks available after an
/// op (free, outside reservations, beyond the next checkpoint's encoding).
fn instance(
    workload: u64,
    ops: u64,
    latency: u32,
    reads: u64,
    pool: &MessagePool,
) -> (Vec<u128>, u64, u64) {
    let faults = Faults {
        latency,
        latency_max: if latency > 0 { 40_000 } else { 0 },
        ..Faults::default()
    };
    let mut shard = Shard::with(
        Store::with_limit(workload, faults, pool, IDENTITY_GRID),
        Manifest::new(PARTS_MAX),
        pool,
        IDENTITY,
    );
    let mut load = SplitMix64(workload ^ u64::from(latency));
    let (mut hashes, mut fewest) = (Vec::new(), u64::MAX);
    for op in 1..=ops {
        shard
            .apply(workload, op, &workload_rows(workload, op))
            .unwrap();
        fewest = fewest.min(shard.store.set.available());
        for _ in 0..reads {
            let len = shard.manifest.len();
            if len > 0 {
                let part = shard
                    .manifest
                    .parts()
                    .nth((load.next_u64() % len as u64) as usize);
                let header = part.expect("a part").header;
                shard
                    .store
                    .read(header, BlockType::PartHeader)
                    .expect("a part reads back");
            }
        }
        if op.is_multiple_of(IDENTITY.checkpoint) {
            hashes.push(shard.store.disk.hash());
        }
    }
    (hashes, shard.written, fewest)
}

/// Two instances fed the same ops have byte-identical data files at every
/// checkpoint, compared by whole-file hash, for 100 random workloads of
/// 1,000,000 ops with `GRANITE_FULL` (2 of 2,880 ops by default): one
/// instance without latency or reads, the other with latency on a third of
/// its disk operations and 3 reads of random parts after each op, so their
/// writes complete in other orders and their grids carry other loads.
#[test]
fn two_instances_have_byte_identical_files_at_every_checkpoint() {
    let (first, count, mut ops) = match std::env::var("GRANITE_WORKLOADS") {
        Ok(range) => {
            let (first, count) = range.split_once(',').expect("first,count");
            (first.parse().unwrap(), count.parse().unwrap(), 1_000_000)
        }
        Err(_) if full() => (0, 100, 1_000_000),
        Err(_) => (0, 2, 3 * IDENTITY.checkpoint),
    };
    ops = env("GRANITE_OPS").map_or(ops, |n| n / IDENTITY.checkpoint * IDENTITY.checkpoint);
    let pool = MessagePool::new(20);
    for workload in first..first + count {
        let start = Instant::now();
        let (hashes, written, fewest) = instance(workload, ops, 0, 0, &pool);
        let (other, _, _) = instance(workload, ops, 330_000, 3, &pool);
        assert_eq!(hashes.len() as u64, ops / IDENTITY.checkpoint);
        if let Some(at) = (0..hashes.len()).find(|&i| hashes[i] != other[i]) {
            panic!(
                "workload {workload}: the files differ at the checkpoint of op {}",
                (at as u64 + 1) * IDENTITY.checkpoint
            );
        }
        println!(
            "workload {workload}: {ops} ops, {} checkpoints identical, {written} blocks written, \
             at fewest {fewest} blocks available, {:.0} s",
            hashes.len(),
            start.elapsed().as_secs_f64()
        );
    }
}

/// The worst case: one row of the longest key and value per op, keys drawn
/// uniformly from 2,048, into parts of 32 rows; production intervals.
const WORST: Shape = Shape {
    interval: FORMAT.compaction_interval_ops,
    capacity: 32 * 68_000,
    checkpoint: FORMAT.checkpoint_interval_ops,
    rows_max: 32,
    compact: true,
};
const WORST_KEYS: u64 = 2_048;

fn worst_row(random: &mut SplitMix64, op: u64) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
    let mut key = (random.next_u64() % WORST_KEYS).to_be_bytes().to_vec();
    key.resize(KEY_SIZE_MAX, 0);
    let mut value = op.to_le_bytes().to_vec();
    value.resize(VALUE_MAX as usize, op as u8);
    vec![(0, key, value)]
}

/// No level holds more parts than its bound at any checkpoint, and the
/// quota covers every compaction (`Shard::apply` asserts it at each half
/// interval), for 10,000,000 ops of the worst-case workload; prints the
/// most parts each level held and the write amplification.
#[test]
#[ignore = "about 10,000,000 rows of 64 KiB, run by hand in a release build"]
fn no_level_passes_its_bound_under_the_worst_case_workload() {
    let ops = env("GRANITE_OPS").unwrap_or(10_000_000);
    let pool = MessagePool::new(20);
    let store = Store::with_limit(1, Faults::default(), &pool, 8 << 30);
    let mut shard = Shard::with(store, Manifest::new(PARTS_MAX), &pool, WORST);
    let mut random = SplitMix64(0x0057_0125);
    let mut most = [0usize; LEVELS as usize];
    let start = Instant::now();
    let row = KEY_SIZE_MAX as u64 + u64::from(VALUE_MAX);
    for op in 1..=ops {
        shard.apply(1, op, &worst_row(&mut random, op)).unwrap();
        if !op.is_multiple_of(WORST.checkpoint) {
            continue;
        }
        for level in 0..LEVELS {
            let parts = shard.manifest.level(0, level).count();
            assert!(
                parts <= parts_bound(level),
                "op {op}: level {level} holds {parts} parts, its bound is {}",
                parts_bound(level)
            );
            most[level as usize] = most[level as usize].max(parts);
        }
        if op.is_multiple_of(1_000 * WORST.checkpoint) {
            println!(
                "op {op}: most parts per level {most:?}, {:.0} s",
                start.elapsed().as_secs_f64()
            );
        }
    }
    let written = shard.written * BLOCK_SIZE as u64;
    println!(
        "{ops} ops: most parts per level {most:?}, bounds {:?}; {} blocks written, {} read; \
         write amplification {:.2} (bytes written / bytes of rows inserted); quota {} steps per op; {:.0} s",
        (0..LEVELS).map(parts_bound).collect::<Vec<_>>(),
        shard.written,
        shard.read,
        written as f64 / (ops * row) as f64,
        shard.trees[0].quota(),
        start.elapsed().as_secs_f64()
    );
}

/// The compaction steps of the worst-case workload, one step a task:
/// prints the time of every step of the tree alone, the slice the shard
/// thread spends compacting, and of the step with its I/O on the simulated
/// disk, which is the simulator's work, not the shard's.
#[test]
#[ignore = "a measurement on the wall clock, run by hand in a release build"]
fn the_slices_of_compaction() {
    let ops = env("GRANITE_OPS").unwrap_or(100_000);
    let pool = MessagePool::new(20);
    let store = Store::with_limit(1, Faults::default(), &pool, 8 << 30);
    let mut shard = Shard::with(store, Manifest::new(PARTS_MAX), &pool, WORST);
    let mut random = SplitMix64(0x0057_0125);
    let (mut steps, mut tasks) = (Histogram::new(), Histogram::new());
    let (mut over, mut slow) = (0, Vec::new());
    for op in 1..=ops {
        loop {
            let start = Instant::now();
            let mut block = pool.acquire().expect("a buffer");
            let bytes = &mut block.bytes_mut().expect("unshared")[..BLOCK_SIZE];
            let io = shard.trees[0].compact_step(&mut shard.store.set, bytes);
            let step = start.elapsed().as_nanos() as u64;
            match io.expect("parts of the format") {
                None => break,
                Some(Io::Chunk) => {}
                Some(Io::Read(reference, kind)) => {
                    drop(block);
                    let read = shard.store.read(reference, kind).expect("reads back");
                    shard.trees[0]
                        .compact_read(&shard.store.set, &read.bytes()[HEADER_SIZE..BLOCK_SIZE])
                        .expect("parts of the format");
                }
                Some(Io::Write(address, kind)) => {
                    let reference = shard.store.write(address, kind, block).expect("no crash");
                    shard.trees[0].compact_written(reference);
                }
            }
            record(&mut steps, &mut slow, step);
            tasks.record(start.elapsed().as_nanos() as u64);
            over += u64::from(step >= SLICE);
        }
        shard.apply(1, op, &worst_row(&mut random, op)).unwrap();
    }
    let quantiles = |h: &Histogram| {
        format!(
            "p50 {} ns, p99.9 {} ns, max {} ns",
            h.quantile(500_000),
            h.quantile(999_000),
            h.max()
        )
    };
    println!(
        "{ops} ops, {} steps; the tree's step: {}, {over} of 1 ms or more; with the simulated I/O: {}",
        steps.count(),
        quantiles(&steps),
        quantiles(&tasks)
    );
    println!("steps of {SLICE} ns or more, (index, ns): {slow:?}");
    assert!(steps.max() < SLICE, "steps ran {slow:?} (index, ns)");
}

/// Point reads of the worst-case workload's tree, its keys of 528 bytes
/// and values of 65,536: after `GRANITE_OPS` ops (20,000 by default), 20
/// batches of 1,000 random keys and 5 of keys written in the last 64 ops,
/// most of them in the memtables, through a block cache of 256 blocks.
/// Prints the time of every start, step and read of a lookup and of each
/// key's add, each a slice of the shard thread, and of each batch with the
/// I/O on the simulated disk.
#[test]
#[ignore = "a measurement on the wall clock, run by hand in a release build"]
fn the_slices_of_point_reads() {
    let ops = env("GRANITE_OPS").unwrap_or(20_000);
    let pool = MessagePool::new(20);
    let store = Store::with_limit(1, Faults::default(), &pool, 8 << 30);
    let mut shard = Shard::with(store, Manifest::new(PARTS_MAX), &pool, WORST);
    let mut random = SplitMix64(0x0057_0125);
    let mut recent = std::collections::VecDeque::new();
    for op in 1..=ops {
        let rows = worst_row(&mut random, op);
        recent.push_back(rows[0].1.clone());
        if recent.len() > 64 {
            recent.pop_front();
        }
        shard.apply(1, op, &rows).unwrap();
    }
    let (batch, batches) = (1_000, 25);
    let mut lookup = Lookup::new(&shard.trees[0], batch, batch);
    let mut cache = Cache::new(248);
    let (mut slices, mut adds, mut batches_time) =
        (Histogram::new(), Histogram::new(), Histogram::new());
    let (mut slow, mut slow_adds) = (Vec::new(), Vec::new());
    let mut found = 0;
    for b in 0..batches {
        let keys: Vec<Vec<u8>> = (0..batch)
            .map(|_| match b < 20 {
                true => {
                    let mut key = (random.next_u64() % WORST_KEYS).to_be_bytes().to_vec();
                    key.resize(KEY_SIZE_MAX, 0);
                    key
                }
                false => recent[(random.next_u64() % recent.len() as u64) as usize].clone(),
            })
            .collect();
        let start = Instant::now();
        let slice = Instant::now();
        lookup.start(&shard.manifest);
        record(&mut slices, &mut slow, slice.elapsed().as_nanos() as u64);
        for k in &keys {
            let slice = Instant::now();
            lookup.add(&shard.trees[0], &shard.manifest, k);
            record(&mut adds, &mut slow_adds, slice.elapsed().as_nanos() as u64);
        }
        loop {
            let slice = Instant::now();
            let step = lookup.step(&shard.manifest, &mut cache);
            let n = match step {
                lookup::Step::Read(reads) => reads.len(),
                lookup::Step::Busy => 0,
                lookup::Step::Done => {
                    record(&mut slices, &mut slow, slice.elapsed().as_nanos() as u64);
                    break;
                }
                step => panic!("{step:?}"),
            };
            record(&mut slices, &mut slow, slice.elapsed().as_nanos() as u64);
            for j in 0..n {
                let (reference, kind) = lookup.reads()[j];
                let block = shard.store.read(reference, kind).expect("reads back");
                let slice = Instant::now();
                lookup.read(&shard.manifest, j, &block.bytes()[..BLOCK_SIZE], &mut cache);
                record(&mut slices, &mut slow, slice.elapsed().as_nanos() as u64);
            }
        }
        batches_time.record(start.elapsed().as_nanos() as u64);
        found += (0..batch).filter(|&i| lookup.get(i).is_some()).count();
    }
    let stats = lookup.stats();
    println!(
        "{ops} ops, {batches} batches of {batch} keys, {found} found: {} reads in {} submissions; \
         slices: {} starts, steps and reads, p50 {} ns, p99.9 {} ns, max {} ns; \
         {} adds ({} from the memtables), p50 {} ns, p99.9 {} ns, max {} ns; \
         a batch with its simulated I/O: p50 {} ns, max {} ns",
        stats.reads,
        stats.submissions,
        slices.count(),
        slices.quantile(500_000),
        slices.quantile(999_000),
        slices.max(),
        adds.count(),
        stats.memtable_hits,
        adds.quantile(500_000),
        adds.quantile(999_000),
        adds.max(),
        batches_time.quantile(500_000),
        batches_time.max()
    );
    println!("slices of {SLICE} ns or more, (index, ns): {slow:?}; adds: {slow_adds:?}");
    assert!(slices.max() < SLICE, "slices ran {slow:?} (index, ns)");
    assert!(adds.max() < SLICE, "adds ran {slow_adds:?} (index, ns)");
}

/// Records `ns` in `h`; a time of [`SLICE`] or more also by its index in the
/// run, so that a slow slice of the work is told from preemption, which falls
/// on another index each run.
fn record(h: &mut Histogram, slow: &mut Vec<(u64, u64)>, ns: u64) {
    if ns >= SLICE {
        slow.push((h.count(), ns));
    }
    h.record(ns);
}
