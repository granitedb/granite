use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeBounds;

use granite_base::constants::FORMAT;
use granite_io::memory::SplitMix64;
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};

use super::*;
use crate::tree::tests::{Disk, compact, drive, encoded, free_set, schema, sum};

const INTERVAL: u64 = 4;
/// Time units of a bucket.
const WIDTH: u64 = 10;
const TABLE: u32 = 7;
type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
type Found = Vec<(Vec<u8>, Vec<u8>)>;
type Keys<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);
const ALL: Keys = (Bound::Unbounded, Bound::Unbounded);

/// A key as the schema lays one out: a partition, then the time column,
/// then an id, each order-preserving.
fn key(partition: u8, time: i64, id: u8) -> Vec<u8> {
    let mut key = vec![partition];
    key.extend(((time as u64) ^ 1 << 63).to_be_bytes());
    key.push(id);
    key
}

/// The column's value in `row`, a row of [`schema`]: its heap, after the
/// slot.
fn raw(row: &[u8]) -> Vec<u8> {
    row[8..].to_vec()
}

fn time(key: &[u8]) -> i64 {
    (u64::from_be_bytes(key[1..9].try_into().unwrap()) ^ 1 << 63) as i64
}

/// A segmented table on a test disk with its model, driven op by op:
/// between ops a few flush and compaction steps of each pool tree drawn
/// from `steps`; every half interval the steps left, the beat, the
/// checkpoint if one is asked for at a whole interval, and the
/// compactions, which release the idle trees.
struct Table {
    segments: Segments,
    set: FreeSet,
    manifest: Manifest,
    disk: Disk,
    model: Rows,
    op: u64,
    checkpoint: bool,
    steps: SplitMix64,
}

impl Table {
    fn new(open_max: usize, rows_max: u64, schedule: u64) -> Table {
        Table {
            segments: Segments::new(
                TABLE,
                WIDTH,
                open_max,
                &schema(),
                60_000,
                INTERVAL,
                rows_max,
            ),
            set: free_set(),
            manifest: Manifest::new(20_000),
            disk: Disk::new(),
            model: Rows::new(),
            op: 0,
            checkpoint: false,
            steps: SplitMix64(schedule),
        }
    }

    /// One op writing `rows`; each row's result, the model taking the rows
    /// written.
    fn op(&mut self, rows: &[(Vec<u8>, Vec<u8>)]) -> Vec<Result<(), Refused>> {
        self.op += 1;
        let op = self.op;
        let mut results = Vec::new();
        for (key, value) in rows {
            let manifest = &mut self.manifest;
            let row = encoded(value);
            let written = self.segments.insert(manifest, time(key), key, &row, op);
            if written.is_ok() {
                self.model.insert(key.clone(), value.clone());
            }
            results.push(written);
        }
        let quota = self.segments.quota();
        let (set, disk) = (&mut self.set, &mut self.disk);
        for tree in self.segments.trees_mut() {
            drive(tree, set, disk, self.steps.next_u64() % 2);
            compact(tree, set, disk, self.steps.next_u64() % quota);
        }
        if op.is_multiple_of(INTERVAL / 2) {
            for tree in self.segments.trees_mut() {
                drive(tree, set, disk, u64::MAX);
                compact(tree, set, disk, u64::MAX);
            }
            self.segments.beat(op, set, &mut self.manifest).unwrap();
            if self.checkpoint && op.is_multiple_of(INTERVAL) {
                self.checkpoint = false;
                for tree in self.segments.trees_mut() {
                    drive(tree, set, disk, u64::MAX);
                }
                self.segments.finish(set, &mut self.manifest).unwrap();
                self.durable();
            }
        }
        let (set, manifest) = (&mut self.set, &self.manifest);
        self.segments.compact(op, set, manifest).unwrap();
        results
    }

    /// Writes the manifest's checkpoint and makes it durable.
    fn durable(&mut self) {
        let mut content = vec![0; granite_columnar::part::CONTENT_SIZE];
        self.manifest.checkpoint(&mut self.set).unwrap();
        while self.manifest.tidy(&mut self.set) {}
        while let Some(address) = self.manifest.encode(&mut self.set, &mut content) {
            self.manifest.written(Reference {
                address,
                checksum: sum(&content),
            });
        }
        self.set.checkpoint();
        self.set.checkpoint_durable();
        // The blocks freed may be written again.
        let set = &self.set;
        self.disk.retain(|&address, _| set.is_acquired(address));
    }

    /// Runs `scan` to its end or its expiry, reading from the disk; the
    /// rows, the header blocks read, and whether it expired.
    fn run(&self, scan: &mut SegmentScan) -> (Found, Vec<u64>, bool) {
        let (mut found, mut headers) = (Found::new(), Vec::new());
        loop {
            match scan.step(&self.segments, &self.manifest) {
                Step::Row(key, value) => found.push((key.to_vec(), raw(value))),
                Step::Chunk => {}
                Step::Corrupt(error) => panic!("a part of the format: {error:?}"),
                Step::Read(reference, kind) => {
                    let (stored, content) = &self.disk[&reference.address];
                    assert_eq!(*stored, kind);
                    if kind == BlockType::PartHeader {
                        headers.push(reference.address);
                    }
                    if scan.read(&self.manifest, &content[HEADER_SIZE..]).is_err() {
                        return (found, headers, true);
                    }
                }
                Step::End => return (found, headers, false),
                Step::Expired => return (found, headers, true),
            }
        }
    }

    /// Every row a scan of `keys` and `times` returns, with the scan and
    /// the header blocks it read.
    fn scan(&self, keys: Keys, times: RangeInclusive<i64>) -> (Found, SegmentScan, Vec<u64>) {
        let mut scan = SegmentScan::new(&self.segments);
        scan.start(&self.segments, &self.manifest, keys, times);
        let (found, headers, expired) = self.run(&mut scan);
        assert!(!expired, "no checkpoint during the scan");
        (found, scan, headers)
    }

    /// The model's rows within `keys` in the buckets that meet `times`, by
    /// bucket, then key.
    fn expected(&self, keys: Keys, times: RangeInclusive<i64>) -> Found {
        if times.is_empty() {
            return Found::new();
        }
        let buckets = bucket(*times.start(), WIDTH)..=bucket(*times.end(), WIDTH);
        let mut rows: Found = (self.model.iter())
            .filter(|(k, _)| keys.contains(&k[..]) && buckets.contains(&bucket(time(k), WIDTH)))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        rows.sort_by_key(|(k, _)| (bucket(time(k), WIDTH), k.clone()));
        rows
    }

    /// The trees of the buckets that meet `times`.
    fn trees(&self, times: RangeInclusive<i64>) -> BTreeSet<u32> {
        let range = bucket(*times.start(), WIDTH)..=bucket(*times.end(), WIDTH);
        let (buckets, _) = self.manifest.buckets(TABLE, range);
        buckets.iter().map(|b| b.tree).collect()
    }

    /// The point read of `key`: a scan of the key and its time.
    fn get(&self, key: &[u8]) -> (Option<Vec<u8>>, SegmentScan) {
        let t = time(key);
        let (found, scan, _) = self.scan((Bound::Included(key), Bound::Included(key)), t..=t);
        assert!(found.len() <= 1 && found.iter().all(|(k, _)| k == key));
        (found.into_iter().next().map(|(_, v)| v), scan)
    }

    /// Runs ops without rows until every tree is released.
    fn settle(&mut self) {
        while self.segments.open().next().is_some() {
            self.op(&[]);
        }
    }
}

#[test]
fn bucket_boundaries_depend_on_the_value_and_the_width_alone() {
    assert_eq!(bucket(0, 10), 1 << 63);
    assert_eq!(bucket(9, 10), 1 << 63);
    assert_eq!(bucket(10, 10), (1 << 63) + 1);
    assert_eq!(bucket(-1, 10), (1 << 63) - 1);
    assert_eq!(bucket(-10, 10), (1 << 63) - 1);
    assert_eq!(bucket(-11, 10), (1 << 63) - 2);
    assert_eq!(bucket(i64::MIN, 1), 0);
    assert_eq!(bucket(i64::MAX, 1), u64::MAX);
    assert_eq!(bucket(i64::MAX, i64::MAX as u64), (1 << 63) + 1);
    // Buckets sort as their times, and each is `width` times wide.
    let mut random = SplitMix64(0xb0c4);
    for _ in 0..if cfg!(miri) { 100 } else { 100_000 } {
        let width = 1 + random.next_u64() % 1_000_000;
        let [a, b] = [0, 1].map(|_| random.next_u64() as i64 >> (random.next_u64() % 64));
        let (low, high) = (a.min(b), a.max(b));
        assert!(bucket(low, width) <= bucket(high, width));
        let start = low.div_euclid(width as i64) * width as i64;
        assert_eq!(bucket(start, width), bucket(low, width));
        if let Some(end) = start.checked_add(width as i64 - 1) {
            assert_eq!(bucket(end, width), bucket(low, width));
        }
        if let Some(next) = start.checked_add(width as i64) {
            assert_eq!(bucket(next, width), bucket(low, width) + 1);
        }
    }
}

/// Random rows of op `op`: 0 to 2, at a time near the op's, or one time in
/// eight late, at any earlier time.
fn rows(random: &mut SplitMix64, op: u64) -> Vec<(Vec<u8>, Vec<u8>)> {
    (0..random.next_u64() % 3)
        .map(|_| {
            let now = op as i64 * 2;
            let time = if random.next_u64().is_multiple_of(8) {
                (random.next_u64() % (now as u64 + 1)) as i64
            } else {
                now - (random.next_u64() % 8) as i64
            };
            let key = key(
                random.next_u64() as u8 % 2,
                time,
                random.next_u64() as u8 % 4,
            );
            (key, vec![op as u8; 1 + (random.next_u64() % 40) as usize])
        })
        .collect()
}

/// A random key bound at a key of a random partition and time.
fn bound(random: &mut SplitMix64, op: u64) -> Bound<Vec<u8>> {
    let key = key(
        random.next_u64() as u8 % 3,
        (random.next_u64() % (op * 2 + 10)) as i64 - 5,
        random.next_u64() as u8 % 5,
    );
    match random.next_u64() % 4 {
        0 => Bound::Unbounded,
        1 => Bound::Excluded(key),
        _ => Bound::Included(key),
    }
}

fn borrowed(keys: &(Bound<Vec<u8>>, Bound<Vec<u8>>)) -> Keys<'_> {
    (
        keys.0.as_ref().map(Vec::as_slice),
        keys.1.as_ref().map(Vec::as_slice),
    )
}

/// Model test of gate 1 on one shard, against a `BTreeMap`: random rows,
/// late ones among them, into a table of 4 open trees, with flushes,
/// compactions, checkpoints and trees released and reopened. After every
/// op a point read of a key written or not, and one op in two a scan of
/// random keys and times, which may span many buckets, give the model's
/// rows; a scan within one partition comes in key order. Its gate size,
/// 1,000 cases of 1,000 ops, runs with `GRANITE_FULL=1 cargo test --release
/// -p granite-lsm model_test_point_reads`; `GRANITE_SEED=<n>` reruns a seed.
/// Smaller by default, and under Miri.
#[test]
fn model_test_point_reads_and_scans_give_the_model() {
    let seed = std::env::var("GRANITE_SEED").map_or(0x5e9_0615, |s| s.parse().unwrap());
    let (cases, ops) = if cfg!(miri) {
        (1, 12u64)
    } else if std::env::var("GRANITE_FULL").is_ok() {
        (1_000, 1_000)
    } else {
        (4, 1_000)
    };
    println!("model test seed {seed:#x}, {cases} cases of {ops} ops");
    let (mut reads, mut scans, mut spanning, mut busy, mut reopened) = (0, 0, 0, 0, 0);
    for case in 0..cases {
        let mut random = SplitMix64(seed ^ case << 32);
        let mut table = Table::new(4, 8, seed ^ case);
        let mut released = BTreeSet::new();
        for op in 1..=ops {
            table.checkpoint |= op.is_multiple_of(64);
            let rows = rows(&mut random, op);
            for ((key, _), result) in rows.iter().zip(table.op(&rows)) {
                match result {
                    Ok(()) => reopened += u64::from(released.remove(&bucket(time(key), WIDTH))),
                    Err(Refused::Busy) => busy += 1,
                    Err(e) => panic!("case {case} op {op}: {e:?}"),
                }
            }
            let open: BTreeSet<u64> = table.segments.open().map(|(b, _)| b).collect();
            let (all, _) = table.manifest.buckets(TABLE, 0..=u64::MAX);
            released.extend(all.iter().map(|b| b.bucket).filter(|b| !open.contains(b)));

            let k = match table.model.keys().nth((random.next_u64() % 64) as usize) {
                Some(k) if !random.next_u64().is_multiple_of(4) => k.clone(),
                _ => key(0, (random.next_u64() % (op * 2)) as i64, 9),
            };
            let (found, scan) = table.get(&k);
            assert_eq!(
                found.as_ref(),
                table.model.get(&k),
                "case {case} op {op}: point read"
            );
            assert!(scan.trees() <= 1, "a point read opens one tree at most");
            reads += 1;

            if random.next_u64().is_multiple_of(2) {
                let keys = (bound(&mut random, op), bound(&mut random, op));
                let [a, b] = [0, 1].map(|_| (random.next_u64() % (op * 2 + 20)) as i64 - 10);
                let times = if random.next_u64().is_multiple_of(8) {
                    a.max(b)..=a.min(b)
                } else {
                    a.min(b)..=a.max(b)
                };
                let (found, scan, _) = table.scan(borrowed(&keys), times.clone());
                let want = table.expected(borrowed(&keys), times.clone());
                assert_eq!(found, want, "case {case} op {op}: {keys:?} {times:?}");
                if !times.is_empty() {
                    let met = table.trees(times.clone()).len() as u64;
                    assert_eq!(scan.trees(), met, "one tree per bucket met");
                }
                if let (
                    Bound::Included(low) | Bound::Excluded(low),
                    Bound::Included(high) | Bound::Excluded(high),
                ) = &keys
                    && low[0] == high[0]
                {
                    let sorted = found.is_sorted_by(|a, b| a.0 < b.0);
                    assert!(sorted, "key order within a partition");
                }
                spanning += u64::from(scan.trees() > 1);
                scans += 1;
            }
        }
    }
    println!(
        "{reads} point reads, {scans} scans, {spanning} over several buckets; \
         {busy} writes refused busy, {reopened} buckets reopened"
    );
    if !cfg!(miri) {
        assert!(
            spanning > 100 && busy > 0 && reopened > 10,
            "the test reaches what it tests"
        );
    }
}

/// Gate 2: rows in 10 buckets, then every tree compacted until no level is
/// over its target and none has a compaction in flight, its parts merged
/// from many flushes into deeper levels. A scan of any range of buckets
/// starts the trees of those buckets alone and reads the headers of their
/// parts alone; before compaction, while the trees are open, too.
#[test]
fn a_time_range_scan_opens_only_its_buckets_trees_also_fully_compacted() {
    let (buckets, ops, open_max) = if cfg!(miri) {
        (2, 4, 2)
    } else {
        (10, 40, FORMAT.time_buckets_open_max as usize)
    };
    let mut table = Table::new(open_max, 2, 0);
    let mut random = SplitMix64(0x7135);
    for b in 0..buckets {
        for i in 0..ops {
            // A row every other op: an interval's fit a part of 2 rows.
            let row = (i % 2 == 0).then(|| {
                let time = b * WIDTH as i64 + (random.next_u64() % WIDTH) as i64;
                (key(0, time, random.next_u64() as u8), vec![b as u8; 30])
            });
            let rows: Vec<_> = row.into_iter().collect();
            assert!(table.op(&rows).iter().all(Result::is_ok));
        }
    }
    let check = |table: &Table, label: &str| {
        let mut ranges = 0;
        for first in -1..=buckets {
            for last in first..=buckets {
                let times = first * WIDTH as i64..=last * WIDTH as i64 + 9;
                let (found, scan, headers) = table.scan(ALL, times.clone());
                assert_eq!(
                    found,
                    table.expected(ALL, times.clone()),
                    "{label} {times:?}"
                );
                let trees = table.trees(times.clone());
                assert_eq!(scan.trees(), trees.len() as u64, "{label} {times:?}");
                assert_eq!(scan.parts(), headers.len() as u64, "{label} {times:?}");
                let parts: BTreeMap<u64, u32> = (table.manifest.parts())
                    .map(|p| (p.header.address, p.tree))
                    .collect();
                assert!(
                    headers.iter().all(|h| trees.contains(&parts[h])),
                    "{label} {times:?}: a part of another bucket read"
                );
                let theirs = (table.manifest.parts()).filter(|p| trees.contains(&p.tree));
                assert_eq!(headers.len(), theirs.count(), "{label} {times:?}");
                ranges += 1;
            }
        }
        ranges
    };
    assert!(table.segments.open().count() > 0);
    check(&table, "open");
    table.settle();
    let deep = (table.manifest.parts()).filter(|p| p.level > 1).count();
    let (all, _) = table.manifest.buckets(TABLE, 0..=u64::MAX);
    assert_eq!(all.len(), buckets as usize);
    for b in all {
        let tree = table.manifest.level(b.tree, 0).count();
        assert!(tree <= 1, "level 0 at its target");
    }
    if !cfg!(miri) {
        assert!(deep > 0, "parts compacted below level 1");
    }
    let ranges = check(&table, "compacted");
    println!(
        "{ranges} ranges, {} parts, {deep} below level 1",
        table.manifest.len()
    );
}

/// The open limit: a table written bucket after bucket, past
/// `time_buckets_open_max` buckets, never meets it, as every bucket left
/// behind is released once idle; then a late row for the first bucket,
/// long released, joins its parts under its tree id, and a point read and
/// a scan across the reopened bucket give the model.
#[test]
fn more_buckets_than_the_pool_in_sequence_and_a_late_row() {
    // Written in sequence, at most 2 buckets are open at once: a pool of 3
    // is never full.
    let (open_max, buckets) = if cfg!(miri) {
        (3, 4)
    } else {
        let max = FORMAT.time_buckets_open_max;
        (max as usize, 2 * max as i64 + 8)
    };
    let mut table = Table::new(open_max, 8, 1);
    let mut most_open = 0;
    for b in 0..buckets {
        for i in 0..INTERVAL {
            let row = (key(0, b * WIDTH as i64 + i as i64, 0), vec![b as u8; 8]);
            assert_eq!(table.op(&[row]), [Ok(())], "bucket {b}");
            most_open = most_open.max(table.segments.open().count());
        }
    }
    assert!(most_open < open_max, "{most_open} open at most");
    table.settle();
    let first = bucket(0, WIDTH);
    let tree = table.manifest.bucket(TABLE, first).unwrap();
    let old: Vec<_> = table
        .manifest
        .parts()
        .filter(|p| p.tree == tree)
        .cloned()
        .collect();
    assert!(!old.is_empty());

    let late = (key(0, 5, 1), b"late".to_vec());
    assert_eq!(table.op(std::slice::from_ref(&late)), [Ok(())]);
    assert_eq!(
        table
            .segments
            .open()
            .map(|(b, t)| (b, t.id))
            .collect::<Vec<_>>(),
        [(first, tree)]
    );
    for settled in [false, true] {
        if settled {
            table.settle();
            let parts: Vec<_> = table.manifest.parts().filter(|p| p.tree == tree).collect();
            assert!(parts.len() > old.len() || parts.iter().any(|p| !old.contains(p)));
        }
        assert_eq!(table.get(&late.0).0, Some(late.1.clone()));
        assert_eq!(table.get(&key(0, 0, 0)).0, Some(vec![0; 8]));
        let times = 0..=2 * WIDTH as i64 - 1;
        let (found, scan, _) = table.scan(ALL, times.clone());
        assert_eq!(found, table.expected(ALL, times));
        assert_eq!((found.len(), scan.trees()), (2 * INTERVAL as usize + 1, 2));
    }
    assert_eq!(
        table.manifest.bucket(TABLE, first),
        Some(tree),
        "the same tree"
    );
}

/// A write to a bucket that is not open, while every tree of the pool is
/// busy, is refused and changes nothing; after the beats, once a tree is
/// released, the same write is accepted.
#[test]
fn a_write_is_refused_only_while_every_tree_is_busy() {
    let mut table = Table::new(2, 8, 2);
    let row = |b: i64| (key(0, b * WIDTH as i64, 0), vec![1]);
    assert_eq!(table.op(&[row(0), row(1)]), [Ok(()), Ok(())]);
    let buckets = table.manifest.buckets(TABLE, 0..=u64::MAX).0.len();
    let before = table.model.clone();
    let mut refused = 0;
    loop {
        // Released at the end of an op, a tree takes a write at the next.
        let busy = table.segments.open().count() == 2
            && table.segments.open().all(|(_, t)| !t.idle(&table.manifest));
        if table.op(&[row(2)]) == [Ok(())] {
            break;
        }
        assert!(busy, "refused while a tree could be released");
        refused += 1;
        assert_eq!(table.manifest.buckets(TABLE, 0..=u64::MAX).0.len(), buckets);
        assert_eq!(table.model, before);
    }
    assert!(refused > 0, "refused while both trees were busy");
    assert_eq!(table.get(&row(2).0).0, Some(vec![1]));
    println!("refused for {refused} ops");
}

/// Gate 3, as far as one shard shows it: two instances fed the same ops,
/// with their steps falling differently between ops, put every row in the
/// same bucket and tree and write the same blocks at the same addresses,
/// manifest included.
#[test]
fn two_instances_fed_the_same_ops_write_the_same_bytes() {
    let (workloads, ops) = if cfg!(miri) { (1, 8u64) } else { (20, 400) };
    for seed in 0..workloads {
        let run = |schedule: u64| {
            let mut random = SplitMix64(seed);
            let mut table = Table::new(4, 8, schedule);
            for op in 1..=ops {
                table.checkpoint |= op.is_multiple_of(32);
                let rows = rows(&mut random, op);
                table.op(&rows);
            }
            table
        };
        let (a, b) = (run(seed), run(!seed));
        assert!(a.disk == b.disk, "workload {seed}: the blocks differ");
        assert!(a.manifest.parts().eq(b.manifest.parts()));
        let all = |t: &Table| t.manifest.buckets(TABLE, 0..=u64::MAX).0.to_vec();
        assert_eq!(all(&a), all(&b));
        assert_eq!(a.manifest.root(), b.manifest.root());
        assert_eq!(a.set.free(), b.set.free());
    }
}

/// A scan expired by a checkpoint while a read is in flight resumes after
/// its last key in the bucket it was reading, and returns every later row
/// once, as the model holds them then.
#[test]
fn an_expired_scan_resumes_in_its_bucket() {
    let mut table = Table::new(4, 4, 3);
    for b in 0..3 {
        for i in 0..INTERVAL * 2 {
            let row = (key(0, b * WIDTH as i64 + i as i64, 0), vec![b as u8; 9]);
            table.op(&[row]);
        }
    }
    table.settle();
    let times = 0..=3 * WIDTH as i64;
    let before = table.expected(ALL, times.clone());
    let mut scan = SegmentScan::new(&table.segments);
    scan.start(&table.segments, &table.manifest, ALL, times.clone());
    let mut rows = Found::new();
    // Rows of the first bucket, until a block is asked for between rows.
    let reference = loop {
        match scan.step(&table.segments, &table.manifest) {
            Step::Row(key, value) => rows.push((key.to_vec(), raw(value))),
            Step::Chunk => {}
            Step::Read(reference, _) if !rows.is_empty() => break reference,
            Step::Read(reference, _) => {
                let content = &table.disk[&reference.address].1[HEADER_SIZE..];
                scan.read(&table.manifest, content).unwrap();
            }
            end => panic!("{end:?} before a block between rows"),
        }
    };
    let bucket_read = scan.bucket();
    table.checkpoint = true;
    while table.checkpoint {
        table.op(&[(key(0, 1, 7), b"new".to_vec())]);
    }
    // The block may be freed by now, and written again or not.
    let freed = vec![0; BLOCK_SIZE];
    let block = table
        .disk
        .get(&reference.address)
        .map_or(&freed, |(_, b)| b);
    assert_eq!(
        scan.read(&table.manifest, &block[HEADER_SIZE..]),
        Err(Expired)
    );
    assert_eq!(rows, before[..rows.len()]);
    let last = rows.last().unwrap().0.clone();
    scan.resume(&table.segments, &table.manifest, &last);
    assert_eq!(scan.bucket(), bucket_read);
    let (rest, _, expired) = table.run(&mut scan);
    assert!(!expired);
    let now = table.expected(ALL, times);
    let after = now.iter().position(|(k, _)| *k == last).unwrap();
    assert_eq!(rest, now[after + 1..]);
}

#[test]
fn a_scan_expired_before_its_next_bucket_returns_a_row_resumes_that_bucket_whole() {
    let mut table = Table::new(4, 4, 3);
    // The later bucket's key sorts before the earlier one's: another partition.
    let (a, b) = (key(1, 5, 0), key(0, WIDTH as i64 + 5, 0));
    table.op(&[(a.clone(), vec![1; 9]), (b.clone(), vec![2; 9])]);
    table.settle();
    let mut scan = SegmentScan::new(&table.segments);
    scan.start(
        &table.segments,
        &table.manifest,
        ALL,
        0..=2 * WIDTH as i64 - 1,
    );
    // The first bucket's row, then the second bucket's first block.
    let mut rows = Found::new();
    let reference = loop {
        match scan.step(&table.segments, &table.manifest) {
            Step::Row(key, value) => rows.push((key.to_vec(), raw(value))),
            Step::Chunk => {}
            Step::Read(reference, _) if !rows.is_empty() => break reference,
            Step::Read(reference, _) => {
                let content = &table.disk[&reference.address].1[HEADER_SIZE..];
                scan.read(&table.manifest, content).unwrap();
            }
            end => panic!("{end:?} before the second bucket's first block"),
        }
    };
    assert_eq!(rows, [(a.clone(), vec![1; 9])]);
    assert_eq!(scan.bucket(), Some(bucket(WIDTH as i64 + 5, WIDTH)));
    table.checkpoint = true;
    while table.checkpoint {
        table.op(&[(key(0, 1, 7), b"new".to_vec())]);
    }
    let freed = vec![0; BLOCK_SIZE];
    let block = table
        .disk
        .get(&reference.address)
        .map_or(&freed, |(_, b)| b);
    assert_eq!(
        scan.read(&table.manifest, &block[HEADER_SIZE..]),
        Err(Expired)
    );
    scan.resume(&table.segments, &table.manifest, &a);
    let (rest, _, expired) = table.run(&mut scan);
    assert!(!expired);
    assert_eq!(rest, [(b, vec![2; 9])]);
}

#[test]
fn a_new_bucket_leaves_room_for_a_flush_of_every_pool_tree() {
    let rows = [
        (key(0, 5, 0), vec![1; 9]),
        (key(0, WIDTH as i64 + 5, 0), vec![2; 9]),
    ];
    // Two buckets would fill the manifest, leaving no room for their flushes.
    let mut table = Table::new(4, 4, 3);
    table.manifest = Manifest::new(2);
    assert_eq!(table.op(&rows), [Err(Refused::ManifestFull); 2]);
    table.settle();
    // Room for one bucket and a part of each of the 4 pool trees.
    let mut table = Table::new(4, 4, 3);
    table.manifest = Manifest::new(5);
    assert_eq!(table.op(&rows), [Ok(()), Err(Refused::ManifestFull)]);
    table.settle();
    let (found, _, _) = table.scan(ALL, 0..=2 * WIDTH as i64 - 1);
    assert_eq!(found, rows[..1]);
}
