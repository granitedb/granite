//! After construction, the memtables never touch the heap, and neither does
//! a step of a flush, a compaction, a started scan or a started lookup.
//!
//! This test binary installs the io tests' global allocator, which counts the
//! allocations of each thread, so the test harness's own threads do not
//! disturb the count.

#[path = "../../io/tests/common/counting_alloc.rs"]
mod counting_alloc;

use std::collections::BTreeMap;
use std::ops::Bound;

use granite_base::constants::FORMAT;
use granite_columnar::codec::Type;
use granite_columnar::part::{Layout, Schema};
use granite_lsm::compaction::Io;
use granite_lsm::lookup::{self, Lookup};
use granite_lsm::manifest::Manifest;
use granite_lsm::memtable::Memtables;
use granite_lsm::scan::{Scan, Step};
use granite_lsm::tree::{Tree, rows_limit};
use granite_storage::cache::Cache;
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE, Reference};
use granite_storage::growth::GridSize;

#[test]
fn a_million_inserts_do_not_allocate() {
    let (inserts, capacity) = if cfg!(miri) {
        (1_000u64, 60_000)
    } else {
        (1_000_000, 64 << 20)
    };
    let mut memtables = Memtables::new(capacity);
    let before = counting_alloc::allocations();
    let mut x = 0u64;
    for i in 0..inserts {
        // A permutation of 0..2^64, so keys arrive out of order and never repeat.
        x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
        memtables
            .insert(&x.to_be_bytes(), &i.to_le_bytes())
            .expect("the arena has room");
        assert_eq!(memtables.get(&x.to_be_bytes()), Some(&i.to_le_bytes()[..]));
    }
    // Overwrites, iteration, freeze, release and a full arena do not allocate either.
    memtables.insert(&x.to_be_bytes(), &[0; 16]).unwrap();
    memtables.freeze();
    let (mutable, frozen) = memtables.split();
    assert_eq!(frozen.unwrap().iter().count() as u64, inserts);
    while mutable.insert(&x.to_be_bytes(), &[0; 3_000]).is_ok() {}
    memtables.release();
    let after = counting_alloc::allocations();
    assert_eq!(after - before, 0, "allocations during {inserts} inserts");
}

/// Runs `f`, adding the allocations it made to `count`.
fn counted<T>(count: &mut u64, f: impl FnOnce() -> T) -> T {
    let before = counting_alloc::allocations();
    let out = f();
    *count += counting_alloc::allocations() - before;
    out
}

#[test]
fn flush_compaction_and_scan_steps_allocate_nothing() {
    // Parts of several chunks per group, natively several data blocks.
    let (rows, capacity) = if cfg!(miri) {
        (700u64, 400_000)
    } else {
        (5_000, 2 << 20)
    };
    // One column of 100 bytes: a row is `_ts` and the value.
    let schema = Schema::new(0, &[Type::fixed(100)], Layout::Columnar);
    let rows_max = rows_limit(&schema).min(rows);
    let mut tree = Tree::new(0, schema, capacity, 4, rows_max);
    let mut steps = 0u64;
    let mut set = FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step));
    set.grown();
    let mut manifest = Manifest::new(10);
    let mut disk = BTreeMap::new();
    // Two parts, the second overwriting every other key of the first, and
    // rows in both memtables: the frozen and the mutable one.
    for (op, step) in [(4, 1), (8, 2), (12, 3), (13, 5)] {
        for i in (0..rows).step_by(step) {
            tree.insert(&(i * 7).to_be_bytes(), &[op as u8; 100], op)
                .unwrap();
        }
        if op < 13 {
            tree.beat(op, &mut set, &mut manifest).unwrap();
        }
        let mut block = vec![0; BLOCK_SIZE];
        while let Some(io) = counted(&mut steps, || tree.step(&mut set, &mut block)) {
            let Io::Write(address, _) = io else { continue };
            // The tree checks no checksum; the address stands in.
            let checksum = u128::from(address);
            disk.insert(address, block[HEADER_SIZE..].to_vec());
            counted(&mut steps, || tree.written(Reference { address, checksum }));
        }
    }
    assert_eq!(steps, 0, "allocations during the flush steps");
    assert!(manifest.len() == 2 && tree.flushing());
    let mut scan = Scan::new(&tree);
    let low = 21u64.to_be_bytes();
    scan.start(
        &tree,
        &manifest,
        (Bound::Excluded(&low), Bound::Unbounded),
        0..=u64::MAX,
    );
    let before = counting_alloc::allocations();
    let (mut count, mut reads) = (0u64, 0u64);
    loop {
        match scan.step(&manifest) {
            Step::Row(key, value) => {
                let i = u64::from_be_bytes(key.try_into().unwrap()) / 7;
                let newest = [(5, 13), (3, 12), (2, 8), (1, 4)]
                    .into_iter()
                    .find(|(step, _)| i % step == 0)
                    .unwrap()
                    .1;
                assert_eq!((i, value[0]), (4 + count, newest));
                count += 1;
            }
            Step::Read(reference, _) => {
                scan.read(&manifest, &disk[&reference.address])
                    .expect("no checkpoint");
                reads += 1;
            }
            Step::Chunk => {}
            Step::Corrupt(error) => panic!("a part of the format: {error:?}"),
            Step::End => break,
            Step::Expired => unreachable!("no checkpoint"),
        }
    }
    let after = counting_alloc::allocations();
    assert_eq!(
        after - before,
        0,
        "allocations during a scan of {count} rows"
    );
    assert_eq!((count, scan.opened()), (rows - 4, 2));
    assert!(reads > 2, "{reads} blocks read");

    // A lookup of keys in the memtables, in the parts and in neither.
    let sealed: BTreeMap<u64, Vec<u8>> = disk
        .iter()
        .map(|(&address, content)| {
            let mut block = vec![0; BLOCK_SIZE];
            block[..16].copy_from_slice(&u128::from(address).to_le_bytes());
            block[HEADER_SIZE..].copy_from_slice(content);
            (address, block)
        })
        .collect();
    // Rows a stride apart, a prime, the largest of them below `rows`.
    let stride = if cfg!(miri) { 11 } else { 19 };
    let keys: Vec<[u8; 8]> = (0..64u64)
        .map(|i| (i * 7 * stride + (i / 2) % 2).to_be_bytes())
        .collect();
    let mut lookup = Lookup::new(&tree, keys.len(), 4);
    let mut cache = Cache::new(16);
    let before = counting_alloc::allocations();
    lookup.start(&manifest);
    keys.iter().for_each(|k| lookup.add(&tree, &manifest, k));
    loop {
        let n = match lookup.step(&manifest, &mut cache) {
            lookup::Step::Read(reads) => reads.len(),
            lookup::Step::Busy => continue,
            lookup::Step::Done => break,
            step => panic!("{step:?}"),
        };
        for j in 0..n {
            let address = lookup.reads()[j].0.address;
            lookup.read(&manifest, j, &sealed[&address], &mut cache);
        }
    }
    let found = (0..keys.len()).filter(|&i| lookup.get(i).is_some()).count();
    let after = counting_alloc::allocations();
    assert_eq!(after - before, 0, "allocations during a lookup");
    assert_eq!(found, keys.len() / 2);
    assert!(lookup.stats().reads > 2);

    // Level 0 holds two parts: a compaction merges them.
    tree.compact(12, &mut set, &manifest).unwrap();
    assert!(tree.compacting());
    let mut block = vec![0; BLOCK_SIZE];
    let mut writes = 0;
    loop {
        let io = counted(&mut steps, || tree.compact_step(&mut set, &mut block)).unwrap();
        match io {
            None => break,
            Some(Io::Chunk) => {}
            Some(Io::Read(reference, _)) => {
                let content = &disk[&reference.address];
                counted(&mut steps, || tree.compact_read(&set, content)).unwrap();
            }
            Some(Io::Write(address, _)) => {
                let checksum = u128::from(address);
                disk.insert(address, block[HEADER_SIZE..].to_vec());
                counted(&mut steps, || {
                    tree.compact_written(Reference { address, checksum })
                });
                writes += 1;
            }
        }
    }
    assert_eq!(steps, 0, "allocations during the compaction steps");
    assert!(writes > 2, "{writes} blocks written");
}
