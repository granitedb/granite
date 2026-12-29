//! The gates of T1.2.5, range scans, that need a disk or many ops: the
//! model test, with flushes, compactions and checkpoints during the scans,
//! and the steps of a 10,000,000-row scan, measured.
//!
//! The full runs, in a release build:
//! `GRANITE_FULL=1 cargo test --release --locked -p granite-sim --test scan -- --nocapture`
//! runs the model test at its gate size, `GRANITE_CASES=<first>,<count>`
//! part of its 1,000 cases. The measurement is ignored by default:
//! `cargo test --release --locked -p granite-sim --test scan -- --ignored --nocapture`,
//! with `GRANITE_ROWS=<n>` for fewer than 10,000,000 rows.

use std::ops::{Bound, RangeBounds};
use std::time::Instant;

use granite_base::constants::FORMAT;
use granite_io::histogram::Histogram;
use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_io::metrics::SLICE;
use granite_lsm::manifest::Manifest;
use granite_lsm::scan::{Scan, Step};
use granite_lsm::tree::rows_limit;
use granite_sim::Faults;
use granite_sim::compaction::{INTERVAL, KEYS, rows};
use granite_sim::flush::{CAPACITY, Rows, Shape, Shard, TREES, schema, value};
use granite_sim::manifest::{PARTS_MAX, Store, draw};
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The `compaction` scenario's shape, with a checkpoint every 64 ops, so a
/// scan sees many beats before a checkpoint expires it.
const MODEL: Shape = Shape {
    interval: INTERVAL,
    capacity: CAPACITY,
    checkpoint: 64,
    rows_max: 4,
    compact: true,
};

type Found = Vec<(Vec<u8>, Vec<u8>)>;
type Keys = (Bound<Vec<u8>>, Bound<Vec<u8>>);

/// A scan in progress: its range, what the model held in it when it
/// started, the rows it returned, and the beats and compaction installs
/// it ran across.
struct Open {
    tree: usize,
    scan: Scan,
    keys: Keys,
    expected: Found,
    found: Found,
    started: u64,
    installs: u64,
}

fn borrowed(keys: &Keys) -> (Bound<&[u8]>, Bound<&[u8]>) {
    (
        keys.0.as_ref().map(Vec::as_slice),
        keys.1.as_ref().map(Vec::as_slice),
    )
}

fn model_rows(model: &Rows, keys: &Keys) -> Found {
    model
        .iter()
        .filter(|(k, _)| borrowed(keys).contains(&k[..]))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// A bound of a random kind on a key drawn from a little more than the
/// keys written.
fn bound(random: &mut SplitMix64) -> Bound<Vec<u8>> {
    let key = (random.next_u64() % (KEYS + 4)).to_be_bytes().to_vec();
    match random.next_u64() % 4 {
        0 => Bound::Unbounded,
        1 => Bound::Excluded(key),
        _ => Bound::Included(key),
    }
}

/// Model test: 1,000 cases (2 without `GRANITE_FULL`) of 1,000 ops of the
/// `compaction` scenario's workload on two trees, against a `BTreeMap` per
/// tree. After a random eighth of the ops a scan of a random range starts
/// on a random tree; after every op each open scan runs up to 8 steps, so
/// scans stay open across writes, flushes and compactions. A scan returns
/// exactly the model's rows in its range when it started, in order. A
/// checkpoint expires it; it then starts again after the last key it
/// returned, and its rest must be the model's then.
#[test]
fn model_test_scans_across_flushes_and_compactions_give_the_model() {
    let seed = 0x5ca7_0125;
    println!("model test seed {seed:#x}");
    let (first, cases) = match env("GRANITE_CASES") {
        Some(range) => {
            let (first, count) = range.split_once(',').expect("first,count");
            (first.parse().unwrap(), count.parse().unwrap())
        }
        None if env("GRANITE_FULL").is_some() => (0, 1_000),
        None => (0, 2),
    };
    let pool = MessagePool::new(20);
    let (mut scans, mut rows_found, mut expiries) = (0u64, 0u64, 0u64);
    let (mut across_flush, mut across_install, mut longest) = (0u64, 0u64, 0u64);
    for case in first..first + cases {
        let seed = seed ^ (case << 32);
        let long = case % 2 == 0;
        let mut shard = Shard::with(
            Store::new(seed, Faults::default(), &pool),
            Manifest::new(PARTS_MAX),
            &pool,
            MODEL,
        );
        let mut models = vec![Rows::new(); TREES as usize];
        let mut random = draw(seed, u64::MAX);
        let mut open: Vec<Open> = Vec::new();
        for op in 1..=1_000 {
            let rows = rows(seed, op, long);
            let compacting = shard.trees.iter().any(|t| t.compacting());
            shard.apply(seed, op, &rows).unwrap();
            for (t, key, value) in rows {
                models[t].insert(key, value);
            }
            let installed = compacting && op.is_multiple_of(INTERVAL / 2);
            if random.next_u64().is_multiple_of(8) {
                let tree = (random.next_u64() % u64::from(TREES)) as usize;
                let keys = (bound(&mut random), bound(&mut random));
                let mut scan = Scan::new(&shard.trees[tree]);
                let manifest = &shard.manifest;
                scan.start(&shard.trees[tree], manifest, borrowed(&keys), 0..=u64::MAX);
                let expected = model_rows(&models[tree], &keys);
                open.push(Open {
                    tree,
                    scan,
                    keys,
                    expected,
                    found: Found::new(),
                    started: op,
                    installs: 0,
                });
            }
            let mut i = 0;
            while i < open.len() {
                let o = &mut open[i];
                o.installs += u64::from(installed && o.started < op);
                let mut end = None;
                for _ in 0..random.next_u64() % 9 {
                    match o.scan.step(&shard.manifest) {
                        Step::Row(key, row) => o.found.push((key.to_vec(), value(row).to_vec())),
                        Step::Chunk => {}
                        Step::Corrupt(error) => panic!("a part of the format: {error:?}"),
                        Step::Read(reference, kind) => {
                            let block = shard.store.read(reference, kind).expect("reads back");
                            o.scan
                                .read(&shard.manifest, &block.bytes()[HEADER_SIZE..BLOCK_SIZE])
                                .expect("no checkpoint between a step and its read");
                        }
                        Step::End => {
                            end = Some(true);
                            break;
                        }
                        Step::Expired => {
                            end = Some(false);
                            break;
                        }
                    }
                }
                let context = || format!("case {case} op {op} tree {} keys {:?}", o.tree, o.keys);
                match end {
                    None => i += 1,
                    Some(true) => {
                        assert!(o.found == o.expected, "{}: other rows", context());
                        scans += 1;
                        rows_found += o.found.len() as u64;
                        across_flush += u64::from(op / INTERVAL > o.started / INTERVAL);
                        across_install += u64::from(o.installs > 0);
                        longest = longest.max(op - o.started);
                        open.swap_remove(i);
                    }
                    Some(false) => {
                        // What it returned so far is the start of what it had to.
                        let returned = o.found.len();
                        assert!(
                            o.expected.starts_with(&o.found),
                            "{}: other rows before it expired",
                            context()
                        );
                        expiries += 1;
                        if let Some((last, _)) = o.found.last() {
                            o.keys.0 = Bound::Excluded(last.clone());
                        }
                        let mut rest = model_rows(&models[o.tree], &o.keys);
                        o.expected.truncate(returned);
                        o.expected.append(&mut rest);
                        let tree = &shard.trees[o.tree];
                        o.scan
                            .start(tree, &shard.manifest, borrowed(&o.keys), 0..=u64::MAX);
                        i += 1;
                    }
                }
            }
        }
        assert!(
            shard.manifest.parts().any(|p| p.level >= 2),
            "case {case}: the trees reach level 2"
        );
    }
    assert!(across_flush > 0 && across_install > 0 && expiries > 0);
    println!(
        "{cases} cases of 1000 ops: {scans} scans, {rows_found} rows; {across_flush} across a \
         flush, {across_install} across a compaction install, open up to {longest} ops; \
         {expiries} expired at a checkpoint and resumed"
    );
}

/// The steps of a scan of 10,000,000 rows (`GRANITE_ROWS` for another
/// number) of 16-byte keys and values, written in ascending order through
/// the production intervals into parts of the most rows the schema allows
/// ([`rows_limit`]), so the tree has
/// levels 0 to 4: prints the time of the start, which copies the
/// memtables' rows, and of every step of the scan alone, which is the
/// shard thread's work, and of the step with its read of the simulated
/// disk, which is the simulator's.
#[test]
#[ignore = "10,000,000 rows on the wall clock, run by hand in a release build"]
fn the_steps_of_a_10_000_000_row_scan() {
    let target: u64 = env("GRANITE_ROWS").map_or(10_000_000, |n| n.parse().unwrap());
    let rows_max = rows_limit(&schema());
    let interval = FORMAT.compaction_interval_ops;
    let per_op = rows_max / interval;
    let shape = Shape {
        interval,
        capacity: CAPACITY,
        checkpoint: FORMAT.checkpoint_interval_ops,
        rows_max,
        compact: true,
    };
    let pool = MessagePool::new(20);
    let store = Store::with_limit(1, Faults::default(), &pool, 8 << 30);
    let mut shard = Shard::with(store, Manifest::new(PARTS_MAX), &pool, shape);
    let start = Instant::now();
    let (mut written, mut op) = (0u64, 0u64);
    while written < target || !op.is_multiple_of(interval) {
        op += 1;
        let count = per_op.min(target - written);
        let rows: Vec<_> = (written..written + count)
            .map(|i| (0, i.to_be_bytes().repeat(2), (!i).to_be_bytes().repeat(2)))
            .collect();
        written += count;
        shard.apply(1, op, &rows).unwrap();
    }
    let levels: Vec<_> = (0..7).map(|l| shard.manifest.level(0, l).count()).collect();
    println!(
        "{written} rows in {op} ops, parts per level {levels:?}, {:.0} s",
        start.elapsed().as_secs_f64()
    );

    let tree = &shard.trees[0];
    let mut scan = Scan::new(tree);
    let start = Instant::now();
    scan.start(
        tree,
        &shard.manifest,
        (Bound::Unbounded, Bound::Unbounded),
        0..=u64::MAX,
    );
    let pin = start.elapsed().as_nanos() as u64;
    let (mut steps, mut tasks) = (Histogram::new(), Histogram::new());
    let (mut count, mut over) = (0u64, 0u64);
    let all = Instant::now();
    loop {
        let start = Instant::now();
        let step = scan.step(&shard.manifest);
        let mut took = start.elapsed().as_nanos() as u64;
        match step {
            Step::Row(key, _) => {
                assert_eq!(key, count.to_be_bytes().repeat(2));
                count += 1;
            }
            Step::Read(reference, kind) => {
                let block = shard.store.read(reference, kind).expect("reads back");
                let read = Instant::now();
                scan.read(&shard.manifest, &block.bytes()[HEADER_SIZE..BLOCK_SIZE])
                    .expect("no checkpoint");
                took += read.elapsed().as_nanos() as u64;
            }
            Step::Chunk => {}
            Step::Corrupt(error) => panic!("a part of the format: {error:?}"),
            Step::End => break,
            Step::Expired => unreachable!("no checkpoint"),
        }
        steps.record(took);
        tasks.record(start.elapsed().as_nanos() as u64);
        over += u64::from(took >= SLICE);
    }
    assert_eq!(count, written);
    let quantiles = |h: &Histogram| {
        format!(
            "p50 {} ns, p99.9 {} ns, max {} ns",
            h.quantile(500_000),
            h.quantile(999_000),
            h.max()
        )
    };
    println!(
        "{count} rows in {} steps, {:.2} s, {} parts opened; start {pin} ns; the scan's step: {}, \
         {over} of 1 ms or more; with the simulated read: {}",
        steps.count(),
        all.elapsed().as_secs_f64(),
        scan.opened(),
        quantiles(&steps),
        quantiles(&tasks)
    );
    assert!(steps.max() < SLICE, "a step ran {} ns", steps.max());
}
