//! The gates of T1.2.6, checkpoint and replay, that need a disk: a crash at
//! every distinct I/O site of the checkpoint sequence recovers; replay is
//! deterministic; a slow checkpoint holds writes back before the log would
//! overwrite an op no durable checkpoint covers, and an append that would
//! fails an assertion; at the grid's size limit the next write that needs a
//! block gets `no_space`, reads keep working and a reopen verifies. The
//! seed gate is the `checkpoint` scenario of the seed runner
//! (`granite_sim::checkpoint`). By hand, in a release build: the crash
//! sites of a range of the scenario's seeds, the slices of a checkpoint and
//! the time of a recovery.

use std::collections::BTreeMap;
use std::time::Instant;

use granite_base::constants::FORMAT;
use granite_io::message_pool::MessagePool;
use granite_lsm::checkpoint::{Checkpoint, Io};
use granite_lsm::manifest::{KEY_SIZE_MAX, Manifest, Part, TIDY};
use granite_lsm::memtable::Memtable;
use granite_lsm::tree::Refused;
use granite_sim::Faults;
use granite_sim::checkpoint::{self, CHECKPOINT, crash, reopen};
use granite_sim::compaction;
use granite_sim::flush::{self, INTERVAL, Reader, Shard, TREES, body};
use granite_sim::manifest::{self, PARTS_MAX, SITES, Store};
use granite_sim::runner::{Event, Log};
use granite_storage::free_set::{CONTENT_SIZE, DURABLE_WORDS, FreeSet};
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};
use granite_storage::growth::GridSize;

const SLOTS: u64 = FORMAT.wal_slot_count;

fn env(name: &str) -> Option<u64> {
    std::env::var(name)
        .ok()
        .map(|v| v.parse().expect("a number"))
}

/// The crash site a run logged.
fn site_of(log: &Log) -> usize {
    log.last()
        .find_map(|e| match e.event {
            Event::Note("crash site", site) => Some(site as usize),
            _ => None,
        })
        .expect("the run logs its crash site")
}

/// For a seed of long values, one of short values and one whose log
/// wraps, a crash at a step of every site of the checkpoint sequence, in
/// the middle of the run, recovers: the scenario's checker holds.
#[test]
fn a_crash_at_every_site_of_the_checkpoint_sequence_recovers() {
    let pool = MessagePool::new(48);
    let seeds = if cfg!(debug_assertions) {
        vec![0, 1]
    } else {
        vec![0, 1, checkpoint::WRAPS]
    };
    for seed in seeds {
        let clean = checkpoint::clean(seed, &pool);
        let sites = clean.store.sites.clone();
        drop(clean);
        for (site, name) in SITES.iter().enumerate().skip(manifest::CHECKPOINT) {
            let steps: Vec<u64> = (1..=sites.len() as u64)
                .filter(|&s| usize::from(sites[s as usize - 1]) == site)
                .collect();
            assert!(!steps.is_empty(), "seed {seed} reaches {name}");
            let at = steps[steps.len() / 2];
            let mut log = Log::new(64);
            let result = checkpoint::run_at(seed, Some(at), &mut log, &pool);
            assert_eq!(site_of(&log), site);
            assert!(result.is_ok(), "seed {seed}, {name}: {result:?}");
            println!("seed {seed}: crash at step {at}, {name}: recovered");
        }
    }
}

/// The memtables of `shard`, as bytes: each tree's mutable one, then its
/// frozen one.
fn memtables(shard: &Shard) -> Vec<Vec<u8>> {
    let mut bytes = Vec::new();
    for tree in &shard.trees {
        let (mutable, frozen) = tree.memtables();
        bytes.push(mutable.bytes().to_vec());
        bytes.push(frozen.map_or(Vec::new(), |m| m.bytes().to_vec()));
    }
    bytes
}

/// Two crashes of one seed at one step leave byte-identical data files,
/// and recovering each gives byte-identical memtables, which hold rows.
#[test]
fn replay_is_deterministic() {
    let pool = MessagePool::new(48);
    for seed in [0, 1, 2, 3] {
        let clean = checkpoint::clean(seed, &pool);
        let at = clean.store.steps * (seed + 2) / 7;
        drop(clean);
        let mut recovered = Vec::new();
        let mut hashes = Vec::new();
        for _ in 0..2 {
            let (shard, _) = crash(seed, at, &pool);
            hashes.push(shard.store.disk.hash());
            let (mut shard, head) = reopen(shard, &pool).expect("reopens");
            shard.replay(seed, head).expect("no crash");
            recovered.push(memtables(&shard));
        }
        assert_eq!(hashes[0], hashes[1], "seed {seed}: the same file");
        assert!(recovered[0].iter().any(|m| !m.is_empty()), "seed {seed}");
        assert!(
            recovered[0] == recovered[1],
            "seed {seed}: the memtables differ"
        );
    }
}

/// Runs a shard of seed 3 to the checkpoint at [`CHECKPOINT`], which is
/// slow: its op and those after it are appended to the log but not
/// applied, until the write entry point holds one back. Returns the shard
/// and the op held back.
fn slow_checkpoint(pool: &MessagePool) -> (Shard<'_>, u64) {
    let seed = 3;
    let rows = |n| compaction::rows(seed, n, false);
    let mut shard = checkpoint::shard(seed, pool);
    for n in 1..CHECKPOINT {
        shard.submit(seed, n, &rows(n)).unwrap();
    }
    let mut n = CHECKPOINT;
    while shard.admits(n) {
        shard.prepare(n, &rows(n)).unwrap();
        n += 1;
    }
    (shard, n)
}

#[test]
fn a_slow_checkpoint_holds_writes_back_before_the_log_wraps() {
    let pool = MessagePool::new(48);
    let (mut shard, held) = slow_checkpoint(&pool);
    assert_eq!(shard.store.committed.op, 0);
    assert_eq!(held, SLOTS + 1, "the first op that would overwrite op 1");
    // The checkpoint finishes; the ops held in the log are applied.
    let rows = |n| compaction::rows(3, n, false);
    for op in CHECKPOINT..held {
        shard.apply(3, op, &rows(op)).unwrap();
    }
    assert_eq!(shard.store.committed.op, SLOTS);
    assert!(shard.admits(held) && shard.admits(2 * SLOTS) && !shard.admits(2 * SLOTS + 1));
    shard.submit(3, held, &rows(held)).unwrap();
}

#[test]
#[should_panic(expected = "the log overwrites only ops a durable checkpoint covers")]
fn an_append_over_an_op_no_durable_checkpoint_covers_fails_an_assertion() {
    let pool = MessagePool::new(48);
    let (mut shard, held) = slow_checkpoint(&pool);
    let parent = shard.store.wal.header_of(held - 1).unwrap().checksum.get();
    let rows = compaction::rows(3, held, false);
    let _ = shard
        .store
        .append(flush::prepare(&pool, held, parent, &rows));
}

/// At the grid's size limit, with every block but a few acquired: the next
/// beat whose flush needs blocks is refused with `NoSpace`, the grid does
/// not grow, every key still reads back; then a crash and a reopen give
/// every key of the ops before the refusal, after replaying them.
#[test]
fn at_the_grid_limit_the_next_write_that_needs_a_block_gets_no_space() {
    let pool = MessagePool::new(48);
    let seed = 6;
    let store = Store::with_limit(seed, Faults::default(), &pool, FORMAT.grid_growth_step);
    let mut shard = Shard::new(store, Manifest::new(PARTS_MAX), &pool);
    let mut models = vec![BTreeMap::new(); TREES as usize];
    let mut refused = None;
    for op in 1.. {
        let rows = flush::rows(seed, op, true);
        shard.prepare(op, &rows).unwrap();
        shard.store.grow().unwrap();
        if op == 1 {
            // Other data fills the grid, all but 64 blocks and those the
            // manifest's checkpoint may take: the 8 flushes up to the first
            // checkpoint (beats at ops 4, 8, 12 and 16, two trees) take at
            // least 5 blocks each, a part of format 5 at its smallest, where
            // the 40 chosen for the minimal part counted 2.
            while shard.store.set.free() > 64 + shard.manifest.checkpoint_blocks_max() {
                shard.store.set.acquire().unwrap();
            }
        }
        for (t, key, value) in &rows {
            shard.trees[*t]
                .insert(key, &flush::encoded(value), op)
                .unwrap();
            models[*t].insert(key.clone(), value.clone());
        }
        if op.is_multiple_of(INTERVAL) {
            shard.flush().unwrap();
            for tree in &mut shard.trees {
                (tree.beat_install(op, &mut shard.store.set, &mut shard.manifest))
                    .expect("the manifest has room");
            }
            for t in 0..shard.trees.len() {
                let tree = &mut shard.trees[t];
                match tree.beat_reserve(op, &mut shard.store.set, &mut shard.manifest) {
                    Ok(()) => {}
                    Err(Refused::NoSpace) => refused = Some(op),
                    Err(Refused::ManifestFull) => panic!("the manifest has room"),
                }
            }
        }
        if refused.is_some() {
            break;
        }
        if op.is_multiple_of(flush::CHECKPOINT) {
            shard.flush().unwrap();
            for tree in &mut shard.trees {
                tree.finish(&mut shard.store.set, &mut shard.manifest)
                    .unwrap();
            }
            shard.store.checkpoint(&mut shard.manifest, op).unwrap();
        }
    }
    let refused = refused.unwrap();
    assert_eq!(shard.store.set.growth(), None, "at the limit");
    assert_eq!(shard.store.set.grid().size(), FORMAT.grid_growth_step);
    assert!(
        shard.store.committed.op > 0,
        "a checkpoint before the refusal"
    );
    let mut reader = Reader::default();
    let read_all =
        |shard: &mut Shard, reader: &mut Reader, models: &[BTreeMap<Vec<u8>, Vec<u8>>]| {
            for (t, model) in models.iter().enumerate() {
                for k in 0..flush::KEYS {
                    let key = k.to_be_bytes();
                    let found = reader.get(shard, t, &key).map(<[u8]>::to_vec);
                    assert_eq!(found.as_ref(), model.get(&key[..]), "tree {t} key {k}");
                }
            }
        };
    read_all(&mut shard, &mut reader, &models);
    println!(
        "refused at op {refused}, checkpoint at op {}",
        shard.store.committed.op
    );

    shard.store.disk.crash();
    let (mut shard, head) = reopen_flush(shard.store, &pool);
    assert_eq!(head, refused);
    shard.replay(seed, refused - 1).expect("no crash");
    // The refused op is in the log, acknowledged: its rows come back, and
    // the beat that needs a block is refused again.
    let rows = flush::body(&shard.store.read_prepare(refused).unwrap());
    for (t, key, value) in &rows {
        shard.trees[*t]
            .insert(key, &flush::encoded(value), refused)
            .unwrap();
    }
    shard.flush().unwrap();
    let mut again = false;
    for tree in &mut shard.trees {
        (tree.beat_install(refused, &mut shard.store.set, &mut shard.manifest)).unwrap();
    }
    for tree in &mut shard.trees {
        again |= tree.beat_reserve(refused, &mut shard.store.set, &mut shard.manifest)
            == Err(Refused::NoSpace);
    }
    assert!(again, "still at the limit");
    read_all(&mut shard, &mut Reader::default(), &models);
}

/// Reopens a store of the `flush` shape.
fn reopen_flush<'a>(mut store: Store<'a>, pool: &'a MessagePool) -> (Shard<'a>, u64) {
    let head = store.recover();
    let manifest = store.load(store.committed.manifest).unwrap();
    (Shard::new(store, manifest, pool), head)
}

/// The crash sites of the scenario's seeds from `GRANITE_FIRST` (0), the
/// next `GRANITE_SEEDS` (1,000), each passing; prints how often each site
/// was hit. The report of the seed gate's crash sites.
#[test]
#[ignore = "a report over many seeds, run by hand in a release build"]
fn crash_sites_of_the_scenario() {
    let first = env("GRANITE_FIRST").unwrap_or(0);
    let seeds = env("GRANITE_SEEDS").unwrap_or(1_000);
    let pool = MessagePool::new(48);
    let mut counts = [0u64; SITES.len()];
    for seed in first..first + seeds {
        let mut log = Log::new(64);
        let result = checkpoint::run(seed, &mut log, &pool);
        assert!(result.is_ok(), "seed {seed}: {result:?}");
        counts[site_of(&log)] += 1;
    }
    println!("seeds {first} to {}:", first + seeds - 1);
    for (site, count) in SITES.iter().zip(counts) {
        println!("{count:>8}  {site}");
    }
}

/// A part of the largest keys, at `address`, so that no two overlap.
fn part(address: u64) -> Part {
    let key = |k: u64| {
        let mut key = k.to_be_bytes().to_vec();
        key.resize(KEY_SIZE_MAX, 0);
        key
    };
    Part {
        tree: 0,
        level: 6,
        key_min: key(2 * address),
        key_max: key(2 * address + 1),
        timestamp_min: 1,
        timestamp_max: 1,
        size: 1,
        header: Reference {
            address,
            checksum: u128::from(address),
        },
    }
}

/// Every step of a checkpoint does at most a fixed share of its work,
/// whatever the manifest's or the grid's size, and the start none that
/// grows with them: with 20,000 parts of the largest keys, three in four
/// replaced so that the log is rewritten, over a grid of 1 TiB with a block
/// released in each of 20,000 bitset words, letting go of the old log and of
/// the 30,000 dropped changes takes a step per [`TIDY`] of them, the free
/// set's encoding a step per block, and freeing the released blocks a step
/// per [`DURABLE_WORDS`] words at least.
#[test]
fn each_step_of_a_checkpoint_does_a_bounded_share_of_its_work() {
    let (parts, words): (usize, usize) = (20_000, 20_000);
    let grid = 1 << 40;
    let mut set = FreeSet::new(GridSize::new(0, grid));
    while set.grid().size() < grid {
        set.grown();
    }
    let mut manifest = Manifest::new(2 * parts);
    let mut addresses = Vec::new();
    for _ in 0..parts {
        let address = set.acquire().unwrap();
        manifest.add(part(address)).unwrap();
        addresses.push(address);
    }
    let filler: Vec<u64> = (0..64 * words).map(|_| set.acquire().unwrap()).collect();
    let mut content = vec![0; BLOCK_SIZE - HEADER_SIZE];
    // The steps of each kind of a checkpoint: work before the manifest's
    // blocks, the manifest's blocks, work before the free set's blocks, and
    // work after the superblock.
    let mut run = |manifest: &mut Manifest, set: &mut FreeSet| -> [usize; 4] {
        let mut checkpoint = Checkpoint::start(manifest, set).unwrap();
        let (mut counts, mut phase) = ([0; 4], 0);
        while let Some(io) = checkpoint.step(manifest, set, &mut content) {
            match io {
                Io::Work => counts[phase] += 1,
                Io::Write(address, kind) => {
                    if kind == BlockType::Manifest {
                        counts[1] += 1;
                    }
                    phase = 2;
                    let reference = Reference {
                        address,
                        checksum: u128::from(address),
                    };
                    checkpoint.written(manifest, reference);
                }
                Io::Sync => checkpoint.synced(),
                Io::Superblock(_) => {
                    checkpoint.committed();
                    phase = 3;
                }
            }
        }
        counts
    };
    let first = run(&mut manifest, &mut set);
    let log = manifest.blocks().len();
    assert_eq!(log, first[1]);
    for (i, &address) in addresses.iter().enumerate() {
        if i % 4 != 0 {
            manifest.remove(&part(address));
            set.release(address);
            let new = set.acquire().unwrap();
            manifest.add(part(new)).unwrap();
        }
    }
    for address in filler.iter().step_by(64) {
        set.release(*address);
    }
    let [tidy, blocks, prepare, freeing] = run(&mut manifest, &mut set);
    let dropped = 2 * (parts - parts / 4);
    assert_eq!(
        tidy,
        (log + dropped) / TIDY,
        "the old log and the changes let go"
    );
    let encoding = ((grid / BLOCK_SIZE as u64 / 64) as usize).div_ceil((CONTENT_SIZE - 32) / 8);
    assert_eq!(
        prepare, encoding,
        "a block of the old encoding and of the new a step"
    );
    assert!(
        freeing >= words.div_ceil(DURABLE_WORDS)
            && freeing <= (words + DURABLE_WORDS).div_ceil(DURABLE_WORDS),
        "{freeing} steps free the released blocks"
    );
    assert!(blocks > 0 && blocks <= log, "a rewrite of {blocks} blocks");
    println!(
        "{tidy} steps let go of {log} log blocks and {dropped} changes, {blocks} manifest blocks, \
         {prepare} steps take the free set's {encoding} blocks, {freeing} free the released blocks"
    );
}

/// The CPU time of each slice of a checkpoint, without its I/O: start, each
/// block encoded, each step of work without I/O, the sync and the
/// superblock's. For a manifest of `GRANITE_PARTS` (4,000) parts of the
/// largest keys, three in four replaced since the last checkpoint so that
/// the log is rewritten, over a grid of `GRANITE_GRID` GiB (16) of which a 64th is
/// released.
#[test]
#[ignore = "a measurement on the wall clock, run by hand in a release build"]
fn the_slices_of_a_checkpoint() {
    let parts = env("GRANITE_PARTS").unwrap_or(4_000);
    let grid = env("GRANITE_GRID").unwrap_or(16) << 30;
    let mut set = FreeSet::new(GridSize::new(0, grid));
    while set.growth().is_some() || set.grid().size() < grid {
        set.grown();
    }
    let mut manifest = Manifest::new(parts as usize * 2);
    let run = |manifest: &mut Manifest, set: &mut FreeSet| -> Vec<(String, f64)> {
        let mut slices = Vec::new();
        let mut content = vec![0; BLOCK_SIZE - HEADER_SIZE];
        let at = Instant::now();
        let mut checkpoint = Checkpoint::start(manifest, set).unwrap();
        slices.push(("start".into(), at.elapsed().as_secs_f64()));
        let mut work = "work: old log and dropped changes let go";
        loop {
            let at = Instant::now();
            let Some(io) = checkpoint.step(manifest, set, &mut content) else {
                break;
            };
            let name = match io {
                Io::Write(address, kind) => {
                    let reference = Reference {
                        address,
                        checksum: u128::from(address),
                    };
                    checkpoint.written(manifest, reference);
                    work = "work: the free set's encoding taken";
                    format!("{kind:?} block")
                }
                Io::Sync => {
                    checkpoint.synced();
                    "sync".into()
                }
                Io::Superblock(_) => {
                    checkpoint.committed();
                    work = "work: released blocks freed";
                    "superblock".into()
                }
                Io::Work => work.into(),
            };
            slices.push((name, at.elapsed().as_secs_f64()));
        }
        slices
    };
    let mut addresses = Vec::new();
    for _ in 0..parts {
        let address = set.acquire().unwrap();
        manifest.add(part(address)).unwrap();
        addresses.push(address);
    }
    // Other blocks, a 64th of the grid, released before the second.
    let filler: Vec<u64> = (0..set.grid().blocks() / 64)
        .map(|_| set.acquire().unwrap())
        .collect();
    run(&mut manifest, &mut set);
    for (i, &address) in addresses.iter().enumerate() {
        if i % 4 != 0 {
            manifest.remove(&part(address));
            set.release(address);
            let new = set.acquire().unwrap();
            manifest.add(part(new)).unwrap();
        }
    }
    for address in filler {
        set.release(address);
    }
    let slices = run(&mut manifest, &mut set);
    let mut worst: BTreeMap<String, (f64, usize)> = BTreeMap::new();
    for (name, seconds) in &slices {
        let w = worst.entry(name.clone()).or_default();
        *w = (w.0.max(*seconds), w.1 + 1);
    }
    println!(
        "{parts} parts, a grid of {} GiB, {} slices:",
        grid >> 30,
        slices.len()
    );
    for (name, (seconds, count)) in worst {
        println!("  {name}: {count} slices, longest {:.1} µs", seconds * 1e6);
    }
}

/// Recovery of a full log of prepares of 1 KiB rows: the superblock, the
/// free set and the log recovered, then every prepare read, decoded and
/// inserted into memtables. `GRANITE_PREPARES` (1,024) prepares of
/// `GRANITE_ROWS` (1,000) rows each, on the simulated disk.
#[test]
#[ignore = "a measurement on the wall clock, run by hand in a release build"]
fn recovery_time_of_a_full_log() {
    let prepares = env("GRANITE_PREPARES").unwrap_or(SLOTS);
    let rows_per = env("GRANITE_ROWS").unwrap_or(1_000);
    let pool = MessagePool::new(48);
    let mut store = Store::new(1, Faults::default(), &pool);
    let mut parent = manifest::ROOT;
    for op in 1..=prepares {
        let rows: Vec<_> = (0..rows_per)
            .map(|r| {
                let key = (op * rows_per + r).to_be_bytes().to_vec();
                // 1 KiB with the key and the row's 7 bytes of framing.
                (0, key, vec![op as u8; 1_009])
            })
            .collect();
        let prepare = flush::prepare(&pool, op, parent, &rows);
        parent = granite_base::header::Header::decode(prepare.bytes())
            .unwrap()
            .checksum
            .get();
        store.append(prepare).unwrap();
    }
    store.disk.crash();
    let at = Instant::now();
    let head = store.recover();
    let recovered = at.elapsed();
    assert_eq!(head, prepares);
    let mut memtable = Memtable::new(64 << 20);
    let (mut rows, mut bytes) = (0u64, 0u64);
    let at = Instant::now();
    for op in 1..=head {
        let prepare = store.read_prepare(op).unwrap();
        for (_, key, value) in body(&prepare) {
            if memtable.insert(&key, &value).is_err() {
                memtable.reset();
                memtable.insert(&key, &value).unwrap();
            }
            rows += 1;
            bytes += (key.len() + value.len()) as u64;
        }
    }
    let replayed = at.elapsed();
    println!(
        "{prepares} prepares, {rows} rows, {} MiB: superblock, free set and log recovered in {:.1} ms; \
         prepares read, decoded and inserted in {:.1} ms",
        bytes >> 20,
        recovered.as_secs_f64() * 1e3,
        replayed.as_secs_f64() * 1e3
    );
}
