//! The gates of T1.2.3, the memtable flush, that need a disk or a clock:
//! the model test, reading through the memtables and the parts on the disk
//! gives the model's content for every key and range; and the slices of a
//! flush of a full memtable, measured. The seed gate is the `flush`
//! scenario of the seed runner (`granite_sim::flush`); the determinism,
//! empty-memtable and writes-during-a-flush gates are unit tests of
//! `granite_lsm::tree`.
//!
//! The full model test runs with `GRANITE_FULL=1`:
//! `GRANITE_FULL=1 cargo test --release --locked -p granite-sim --test flush -- --nocapture`.
//! The measurement is ignored by default:
//! `cargo test --release --locked -p granite-sim --test flush -- --ignored --nocapture`.

use std::collections::BTreeMap;
use std::time::Instant;

use granite_base::constants::FORMAT;
use granite_io::event_loop::Slice;
use granite_io::histogram::Histogram;
use granite_io::memory::{Hub, Memory, SplitMix64};
use granite_io::message_pool::MessagePool;
use granite_io::metrics::SLICE;
use granite_io::{Io, Peer, Time};
use granite_lsm::manifest::{Manifest, Part};
use granite_lsm::tree::Tree;
use granite_sim::Faults;
use granite_sim::flush::{INTERVAL, KEYS, Shard, TREES, read, rows};
use granite_sim::manifest::{PARTS_MAX, Store, draw};
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{BLOCK_SIZE, Event, Grid, HEADER_SIZE};
use granite_storage::growth::GridSize;

fn full() -> bool {
    std::env::var_os("GRANITE_FULL").is_some()
}

type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
type Found<'a> = BTreeMap<&'a [u8], &'a [u8]>;

/// Reads through the memtables and the parts of one shard; each part is
/// read from the disk once, as parts never change.
#[derive(Default)]
struct Reader {
    parts: BTreeMap<(u64, u128), Rows>,
}

impl Reader {
    /// Reads every part `parts` names that is not read yet.
    fn read(&mut self, store: &mut Store, parts: &[Part]) {
        for part in parts {
            let id = (part.header.address, part.header.checksum);
            self.parts.entry(id).or_insert_with(|| {
                let (_, rows) = read(store, part).expect("the part reads back");
                rows.into_iter().collect()
            });
        }
    }

    fn rows(&self, part: &Part) -> &Rows {
        &self.parts[&(part.header.address, part.header.checksum)]
    }

    /// The newest value of `key` in tree `t`.
    fn get<'a>(&'a mut self, shard: &'a mut Shard, t: usize, key: &[u8]) -> Option<&'a [u8]> {
        let mut parts = Vec::new();
        shard
            .manifest
            .for_key(t as u32, key, |p| parts.push(p.clone()));
        self.read(&mut shard.store, &parts);
        let (this, shard) = (&*self, &*shard);
        shard.trees[t].get(key).or_else(|| {
            parts
                .iter()
                .find_map(|p| this.rows(p).get(key).map(Vec::as_slice))
        })
    }

    /// The newest value of every key of tree `t` from `min` to `max`.
    fn range<'a>(
        &'a mut self,
        shard: &'a mut Shard,
        t: usize,
        min: &[u8],
        max: &[u8],
    ) -> Found<'a> {
        let mut parts = Vec::new();
        shard
            .manifest
            .for_range(t as u32, min, max, |p| parts.push(p.clone()));
        self.read(&mut shard.store, &parts);
        let (this, shard) = (&*self, &*shard);
        let mut found = Found::new();
        let (mutable, frozen) = shard.trees[t].memtables();
        for memtable in [Some(mutable), frozen].into_iter().flatten() {
            for (key, value) in memtable.iter_from(min).take_while(|(k, _)| *k <= max) {
                found.entry(key).or_insert(value);
            }
        }
        for part in &parts {
            for (key, value) in this.rows(part).range(min.to_vec()..=max.to_vec()) {
                found.entry(key).or_insert(value);
            }
        }
        found
    }
}

/// The model's rows from `min` to `max`.
fn model_range<'a>(model: &'a Rows, min: &[u8], max: &[u8]) -> Found<'a> {
    model
        .range(min.to_vec()..=max.to_vec())
        .map(|(k, v)| (&k[..], &v[..]))
        .collect()
}

/// Model test: 1,000 cases (2 without `GRANITE_FULL`) of 1,000 ops of the
/// `flush` scenario's workload, without crashes, against a `BTreeMap` per
/// tree. After every beat, and after a quarter of the other ops, while a
/// flush is in progress, every key of the model, keys it lacks, the whole
/// range and 16 random ranges are read through the memtables and the parts
/// on the disk and compared with the model.
#[test]
fn model_test_reads_through_memtables_and_parts_give_the_model() {
    let seed = 0x0f1a_5eed;
    println!("model test seed {seed:#x}");
    let cases = if full() { 1_000 } else { 2 };
    let pool = MessagePool::new(20);
    let (mut checks, mut parts, mut reads) = (0u64, 0, 0u64);
    for case in 0..cases {
        let seed = seed ^ (case << 32);
        let long = case % 2 == 0;
        let mut shard = Shard::new(
            Store::new(seed, Faults::default(), &pool),
            Manifest::new(PARTS_MAX),
            &pool,
        );
        let mut models = vec![Rows::new(); TREES as usize];
        let mut reader = Reader::default();
        let mut random = draw(seed, u64::MAX);
        for op in 1..=1_000 {
            shard.op(seed, op, long).unwrap();
            for (t, key, value) in rows(seed, op, long) {
                models[t].insert(key, value);
            }
            if !op.is_multiple_of(INTERVAL) && !random.next_u64().is_multiple_of(4) {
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
        parts += shard.manifest.len();
    }
    println!("{cases} cases of 1000 ops: {checks} checks, {reads} key reads, {parts} parts");
}

/// A monotonic clock on the wall.
struct Wall(Instant);

impl Time for Wall {
    fn monotonic(&self) -> u64 {
        self.0.elapsed().as_nanos() as u64
    }
    fn realtime(&self) -> i64 {
        0
    }
}

/// The flush of a full memtable as the shard thread runs it: tasks that
/// step it, one block a step, until their `Slice` expires, writing through
/// the grid to the in-memory backend. The memtable holds the most one
/// interval of ops can write, 32 messages of 1 MiB, in rows of a 16-byte
/// key and 100 to 2,000 bytes of value. Prints every task's time, the beat
/// and the finish included.
#[test]
#[ignore = "a measurement on the wall clock, run by hand in a release build"]
fn the_slices_of_a_flush_of_a_full_memtable() {
    let capacity = FORMAT.compaction_interval_ops as u32 * FORMAT.message_size_max as u32;
    let mut tree = Tree::new(0, capacity, FORMAT.compaction_interval_ops);
    let mut random = SplitMix64(7);
    let mut rows = 0u64;
    loop {
        let key = [
            random.next_u64().to_be_bytes(),
            random.next_u64().to_be_bytes(),
        ]
        .concat();
        let value = vec![rows as u8; 100 + (random.next_u64() % 1_901) as usize];
        if tree.insert(&key, &value, 1).is_err() {
            break;
        }
        rows += 1;
    }
    let mut set = FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step));
    set.grown();
    let mut manifest = Manifest::new(16);
    let sector = FORMAT.sector_size;
    let mut io = Memory::new(
        &Hub::new(),
        Peer(0),
        [sector, sector, sector, 128 << 20],
        32,
        1,
    );
    let mut grid = Grid::new(1 << 40, 16);
    let pool = MessagePool::new(20);
    let clock = Wall(Instant::now());
    let mut tasks = Histogram::new();
    let mut task = |work: &mut dyn FnMut() -> bool| {
        let start = clock.monotonic();
        let done = work();
        tasks.record(clock.monotonic() - start);
        done
    };
    let (mut blocks, mut in_flight) = (0, 0);
    task(&mut || {
        tree.beat(32, &mut set, &mut manifest).unwrap();
        true
    });
    while !task(&mut || {
        let slice = Slice::start(&clock);
        loop {
            while let Some(completion) = io.poll() {
                assert!(matches!(grid.complete(completion), Event::Written { .. }));
                in_flight -= 1;
            }
            let mut block = pool.acquire().expect("a buffer");
            let content = &mut block.bytes_mut().unwrap()[HEADER_SIZE..BLOCK_SIZE];
            let Some((address, kind)) = tree.step(&mut set, content) else {
                return in_flight == 0;
            };
            let reference = grid.write(&mut io, address, kind, block).expect("room");
            tree.written(reference);
            (blocks, in_flight) = (blocks + 1, in_flight + 1);
            if slice.expired(&clock) {
                return false;
            }
        }
    }) {}
    task(&mut || {
        tree.finish(&mut set, &mut manifest).unwrap();
        true
    });
    println!(
        "{rows} rows, {blocks} blocks, {} tasks: p50 {} ns, p99.9 {} ns, max {} ns",
        tasks.count(),
        tasks.quantile(500_000),
        tasks.quantile(999_000),
        tasks.max()
    );
    assert_eq!(manifest.len(), 1);
    assert!(tasks.max() < SLICE, "a task ran {} ns", tasks.max());
}
