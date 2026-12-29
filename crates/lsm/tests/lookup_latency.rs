//! The latency of a point read through the parts of a tree (T1.3.5), on
//! this machine's own drive: ignored, run by hand in a release build for
//! the report. Numbers from a development machine are interim; the gate
//! asks for real hardware.
//!
//! A tree of 7 parts, part `p` at level `p` holding the keys equal to `p`
//! modulo 7, of random values, is written through the grid into a data file
//! opened past the system's cache (`O_DIRECT` on Linux, `F_NOCACHE` on
//! macOS), so a read the block cache misses goes to the drive. A
//! lookup of a key at depth `d` passes the filters of the parts above it
//! and reads the part at level `d`. Each lookup is timed from its start to
//! its end, its reads submitted together and completed through the
//! system's own backend, io_uring on Linux and the portable one on macOS,
//! which runs one read at a time, in four states of the block cache:
//!
//! - cold: empty;
//! - warm: every part's header, filter, key index and ordinal index blocks
//!   and the data blocks of its key chunks, what document 01 section 4
//!   expects cached;
//! - key chunk not cached: warm, less the data blocks of key chunks;
//! - all: every block of every part.
//!
//! After each lookup the blocks it read are dropped from the cache again,
//! but in the state "all". Every step and read of a lookup is timed too: a
//! slice of the shard thread, which must stay under 1 ms.
//!
//! `GRANITE_COLUMNS` sets the columns (20 by default), `GRANITE_ROWS` the
//! rows a part (20,000), and `GRANITE_CACHED` the states, a list of `cold`,
//! `warm`, `key-chunk-not` and `all` (all four).

use std::collections::BTreeSet;
use std::time::Instant;

use granite_base::constants::FORMAT;
use granite_columnar::codec::Type;
use granite_columnar::part::{Header, Layout, Schema};
use granite_io::histogram::Histogram;
use granite_io::message_pool::MessagePool;
#[cfg(target_os = "macos")]
use granite_io::portable::Portable as Backend;
#[cfg(target_os = "linux")]
use granite_io::uring::Uring as Backend;
use granite_io::{Completion, Tag};
use granite_lsm::compaction::Io;
use granite_lsm::lookup::{Lookup, Step};
use granite_lsm::manifest::{Manifest, Part};
use granite_lsm::tree::{Tree, rows_limit};
use granite_storage::cache::Cache;
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, Reference};
use granite_storage::growth::GridSize;

const TAG: Tag = 1 << 40;
const SLICE: u64 = 1_000_000;

fn env(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.parse().ok())
}

fn key(k: u64) -> [u8; 8] {
    k.to_be_bytes()
}

/// The drive, through the grid.
struct Drive {
    io: Backend,
    grid: Grid,
    pool: MessagePool,
}

impl Drive {
    fn complete(&mut self) -> Event {
        loop {
            if let Some(completion) = self.io.poll() {
                if let Completion::Fsync { .. } = completion {
                    continue;
                }
                return self.grid.complete(completion);
            }
        }
    }

    fn write(&mut self, address: u64, kind: BlockType, block: &[u8]) -> Reference {
        let mut message = self.pool.acquire().expect("a buffer");
        message.bytes_mut().expect("unshared")[..BLOCK_SIZE].copy_from_slice(block);
        let reference = self
            .grid
            .write(&mut self.io, address, kind, message)
            .unwrap();
        match self.complete() {
            Event::Written { reference: r } => assert_eq!(r, reference),
            event => panic!("{event:?}"),
        }
        reference
    }

    /// Reads every block of `reads`, 32 at once: a columnar lookup of many
    /// groups submits more reads than the pool has buffers. The portable
    /// backend runs one read at a time either way.
    fn read_all(&mut self, reads: &[(Reference, BlockType)], out: &mut Vec<(Reference, Vec<u8>)>) {
        out.clear();
        for batch in reads.chunks(32) {
            for &(reference, kind) in batch {
                let message = self.pool.acquire().expect("a buffer");
                self.grid
                    .read(&mut self.io, reference, kind, message)
                    .unwrap();
            }
            for _ in batch {
                match self.complete() {
                    Event::Read { reference, result } => {
                        let block = result.expect("the block reads back");
                        out.push((reference, block.bytes()[..BLOCK_SIZE].to_vec()));
                    }
                    event => panic!("{event:?}"),
                }
            }
        }
    }
}

/// The tree of the module's doc in `layout`, `rows` rows a part, on a data
/// file in `dir`.
fn build(
    layout: Layout,
    rows: u64,
    columns: usize,
    dir: &std::path::Path,
) -> (Tree, Manifest, Drive) {
    let types = vec![Type::fixed(16); columns];
    let schema = Schema::new(0, &types, layout.clone());
    assert!(rows <= rows_limit(&schema));
    let capacity = u32::try_from(rows * (64 + 17 * columns as u64) + (1 << 21)).unwrap();
    let mut tree = Tree::new(0, schema.clone(), capacity, 4, rows);
    let mut set = FreeSet::new(GridSize::new(0, 16 * FORMAT.grid_growth_step));
    set.grown();
    let grid_size = set.grid().size();
    let sector = FORMAT.sector_size;
    let path = dir.join("data");
    let _ = std::fs::remove_file(&path);
    let zones = [sector, sector, sector, grid_size];
    let pool = MessagePool::new(64);
    #[cfg(target_os = "macos")]
    let io = Backend::open(&path, zones, 64).unwrap();
    #[cfg(target_os = "linux")]
    let io = Backend::open(&path, zones, 64, &pool).unwrap();
    let mut drive = Drive {
        io,
        grid: Grid::new(TAG, 64),
        pool,
    };
    let mut manifest = Manifest::new(100);
    let mut block = vec![0; BLOCK_SIZE];
    // Random values: no codec packs them, so each column takes its bytes.
    let mut random = granite_io::memory::SplitMix64(0x7135);
    for p in 0..7u8 {
        let op = 4 * (u64::from(p) + 1);
        for n in 0..rows {
            let cells: Vec<[u8; 16]> = (0..columns)
                .map(|_| {
                    (u128::from(random.next_u64()) << 64 | u128::from(random.next_u64()))
                        .to_le_bytes()
                })
                .collect();
            let cells: Vec<Option<&[u8]>> = cells.iter().map(|c| Some(&c[..])).collect();
            let mut row = Vec::new();
            schema.table_row(&cells, &mut row);
            tree.insert(&key(7 * n + u64::from(p)), &row, op).unwrap();
        }
        tree.beat(op, &mut set, &mut manifest).unwrap();
        // The flush's longest step, for the writer's slices: (ns, index).
        let (mut steps, mut longest) = (0u64, (0, 0));
        loop {
            let start = Instant::now();
            let Some(io) = tree.step(&mut set, &mut block) else {
                break;
            };
            longest = longest.max((start.elapsed().as_nanos() as u64, steps));
            steps += 1;
            let Io::Write(address, kind) = io else {
                continue;
            };
            let reference = drive.write(address, kind, &block);
            tree.written(reference);
        }
        println!(
            "{layout:?} part {p}: {steps} flush steps, the longest {} ns at step {}",
            longest.0, longest.1
        );
        tree.finish(&mut set, &mut manifest).unwrap();
        let part = manifest.level(0, 0).next().unwrap().clone();
        manifest.remove(&part);
        manifest.add(Part { level: p, ..part }).unwrap();
    }
    (tree, manifest, drive)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Cached {
    Cold,
    Warm,
    KeyChunkNot,
    All,
}

/// Each part's blocks: those [`Cached::Warm`] holds, and its key chunks'
/// data blocks among them, and all of them.
fn blocks(manifest: &Manifest, drive: &mut Drive) -> [Vec<(Reference, BlockType)>; 3] {
    let mut out: [Vec<(Reference, BlockType)>; 3] = Default::default();
    let mut read = Vec::new();
    for part in manifest.parts() {
        drive.read_all(&[(part.header, BlockType::PartHeader)], &mut read);
        let h = Header::decode(&read[0].1[HEADER_SIZE..]).unwrap();
        let data = BlockType::PartData;
        out[0].push((part.header, BlockType::PartHeader));
        out[0].extend(
            h.blocks[h.data_blocks as usize..]
                .iter()
                .map(|&r| (r, data)),
        );
        let mut keyed = BTreeSet::new();
        for k in 0..u64::from(h.key_chunks) {
            drive.read_all(&[(h.blocks[h.place(k).0], data)], &mut read);
            keyed.insert(h.entry(k, &read[0].1[HEADER_SIZE..]).unwrap().block);
        }
        out[1].extend(keyed.iter().map(|&b| (h.blocks[b as usize], data)));
        out[2].push((part.header, BlockType::PartHeader));
        out[2].extend(h.blocks.iter().map(|&r| (r, data)));
    }
    let [warm, keys, all] = out;
    let warm = warm.into_iter().chain(keys.iter().copied()).collect();
    [warm, keys, all]
}

fn fill(cache: &mut Cache, drive: &mut Drive, blocks: &[(Reference, BlockType)]) {
    let mut read = Vec::new();
    for chunk in blocks.chunks(32) {
        drive.read_all(chunk, &mut read);
        read.iter().for_each(|(r, b)| cache.insert(*r, b));
    }
}

fn quantiles(h: &Histogram) -> String {
    let us = |ns: u64| format!("{:.1}", ns as f64 / 1_000.0);
    format!(
        "{} | {} | {}",
        us(h.quantile(500_000)),
        us(h.quantile(990_000)),
        us(h.quantile(999_000))
    )
}

#[test]
#[ignore = "a measurement on this machine's drive, run by hand in a release build"]
fn point_read_latency_by_depth() {
    let lookups = env("GRANITE_LOOKUPS").unwrap_or(1_000);
    let rows = env("GRANITE_ROWS").unwrap_or(20_000);
    let columns = env("GRANITE_COLUMNS").unwrap_or(20) as usize;
    let states = std::env::var("GRANITE_CACHED").unwrap_or("cold,warm,key-chunk-not,all".into());
    let states: Vec<Cached> = (states.split(','))
        .map(|s| match s {
            "cold" => Cached::Cold,
            "warm" => Cached::Warm,
            "key-chunk-not" => Cached::KeyChunkNot,
            "all" => Cached::All,
            s => panic!("GRANITE_CACHED: no state {s}"),
        })
        .collect();
    let dir = std::env::var("GRANITE_BENCH_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| {
            std::env::temp_dir().join(format!("granite-lookup-{}", std::process::id()))
        });
    std::fs::create_dir_all(&dir).unwrap();
    println!(
        "{lookups} lookups a line, parts of {rows} rows of {columns} columns of 16 bytes and `_ts`, data file in {}",
        dir.display()
    );
    println!("| Layout | Cache | Depth | Reads a lookup | Median µs | p99 µs | p99.9 µs |");
    println!("|---|---|---|---|---|---|---|");
    let (mut slices, mut slow) = (Histogram::new(), Vec::new());
    for layout in [Layout::Row, Layout::Columnar] {
        let (tree, manifest, mut drive) = build(layout.clone(), rows, columns, &dir);
        let [warm, keyed, all] = blocks(&manifest, &mut drive);
        let mut lookup = Lookup::new(&tree, 1, 8);
        let mut random = granite_io::memory::SplitMix64(0x7135);
        for &cached in &states {
            let mut cache = Cache::new((4 * all.len()).next_multiple_of(8));
            let base: Vec<(Reference, BlockType)> = match cached {
                Cached::Cold => vec![],
                Cached::Warm => warm.clone(),
                Cached::KeyChunkNot => {
                    let keyed: BTreeSet<u64> = keyed.iter().map(|(r, _)| r.address).collect();
                    warm.iter()
                        .copied()
                        .filter(|(r, _)| !keyed.contains(&r.address))
                        .collect()
                }
                Cached::All => all.clone(),
            };
            fill(&mut cache, &mut drive, &base);
            let kept: BTreeSet<u64> = base.iter().map(|(r, _)| r.address).collect();
            for depth in 0..7u64 {
                let mut latency = Histogram::new();
                let before = lookup.stats().reads;
                let mut read = Vec::new();
                for _ in 0..lookups {
                    let k = key(7 * (random.next_u64() % rows) + depth);
                    let start = Instant::now();
                    lookup.start(&manifest);
                    lookup.add(&tree, &manifest, &k);
                    let mut done = Vec::new();
                    loop {
                        let slice = Instant::now();
                        let step = lookup.step(&manifest, &mut cache);
                        let reads: Vec<(Reference, BlockType)> = match step {
                            Step::Read(reads) => reads.to_vec(),
                            Step::Busy => {
                                record(&mut slices, &mut slow, slice);
                                continue;
                            }
                            Step::Done => {
                                record(&mut slices, &mut slow, slice);
                                break;
                            }
                            step => panic!("{step:?}"),
                        };
                        record(&mut slices, &mut slow, slice);
                        drive.read_all(&reads, &mut read);
                        for (j, (reference, _)) in reads.iter().enumerate() {
                            let at = read.iter().position(|(r, _)| r == reference).unwrap();
                            let (_, block) = read.swap_remove(at);
                            let slice = Instant::now();
                            lookup.read(&manifest, j, &block, &mut cache);
                            record(&mut slices, &mut slow, slice);
                            done.push(reference.address);
                        }
                    }
                    latency.record(start.elapsed().as_nanos() as u64);
                    assert!(lookup.get(0).is_some(), "the key is in its part");
                    if cached != Cached::All {
                        done.iter()
                            .filter(|a| !kept.contains(a))
                            .for_each(|&a| cache.release(a));
                    }
                }
                let reads = (lookup.stats().reads - before) as f64 / lookups as f64;
                println!(
                    "| {layout:?} | {cached:?} | {depth} | {reads:.2} | {} |",
                    quantiles(&latency)
                );
            }
        }
        drop(drive);
    }
    let _ = std::fs::remove_dir_all(&dir);
    println!(
        "slices: {} steps and reads, p50 {} ns, p99.9 {} ns, max {} ns",
        slices.count(),
        slices.quantile(500_000),
        slices.quantile(999_000),
        slices.max()
    );
    println!("slices of {SLICE} ns or more, (index, ns): {slow:?}");
    assert!(slices.max() < SLICE, "slices ran {slow:?} (index, ns)");
}

/// Records the slice started at `slice`; one of [`SLICE`] or more also by its
/// index in the run, so that a slow slice of the work is told from preemption,
/// which falls on another index each run.
fn record(slices: &mut Histogram, slow: &mut Vec<(u64, u64)>, slice: Instant) {
    let ns = slice.elapsed().as_nanos() as u64;
    if ns >= SLICE {
        slow.push((slices.count(), ns));
    }
    slices.record(ns);
}
