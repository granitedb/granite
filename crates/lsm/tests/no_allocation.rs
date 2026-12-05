//! After construction, the memtables never touch the heap, and a started
//! scan allocates nothing per row.
//!
//! This test binary installs the io tests' global allocator, which counts the
//! allocations of each thread, so the test harness's own threads do not
//! disturb the count.

#[path = "../../io/tests/common/counting_alloc.rs"]
mod counting_alloc;

use std::collections::BTreeMap;
use std::ops::Bound;

use granite_base::constants::FORMAT;
use granite_lsm::manifest::Manifest;
use granite_lsm::memtable::Memtables;
use granite_lsm::part::DATA_BLOCKS_MAX;
use granite_lsm::scan::{Scan, Step};
use granite_lsm::tree::Tree;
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

#[test]
fn a_scan_allocates_nothing_per_row() {
    // Under Miri parts of two data blocks and one; natively of four and
    // two, at most the 5,459 rows of a part.
    let (rows, capacity) = if cfg!(miri) {
        (1_300u64, 400_000)
    } else {
        (5_000, 2 << 20)
    };
    let mut tree = Tree::new(0, capacity, 4, DATA_BLOCKS_MAX as u64);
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
        while let Some((address, _)) = tree.step(&mut set, &mut block) {
            // The tree checks no checksum; the address stands in.
            let checksum = u128::from(address);
            disk.insert(address, block[HEADER_SIZE..].to_vec());
            tree.written(Reference { address, checksum });
        }
    }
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
}
