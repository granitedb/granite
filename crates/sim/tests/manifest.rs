//! The gates of T1.2.2, the manifest, that need a disk: the model test, a
//! reload from disk after any changes equals the manifest in memory; and a
//! log block that fails verification is reported for repair and never
//! partially applied. The seed gate is the `manifest` scenario of the seed
//! runner (`granite_sim::manifest`); the overlap, lookup, determinism and
//! log-bound gates are unit tests of `granite_lsm::manifest`.
//!
//! The full model test runs with `GRANITE_FULL=1`:
//! `GRANITE_FULL=1 cargo test --release --locked -p granite-sim --test manifest -- --nocapture`.

use std::collections::BTreeMap;

use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_io::{Storage, Zone};
use granite_lsm::manifest::{Full, Manifest, Part};
use granite_sim::Faults;
use granite_sim::manifest::{PARTS_MAX, Store, draw, new_part};
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE, ReadError};

fn full() -> bool {
    std::env::var_os("GRANITE_FULL").is_some()
}

/// The parts of `tree` in `model` that `keep` selects, newest first as a
/// lookup returns them: level 0 by descending timestamp maximum, then by
/// level, by key within a level.
fn newest_first(
    model: &BTreeMap<(u32, u8, u64), Part>,
    tree: u32,
    keep: impl Fn(&Part) -> bool,
) -> Vec<&Part> {
    let mut parts: Vec<&Part> = model
        .values()
        .filter(|p| p.tree == tree && keep(p))
        .collect();
    parts.sort_by_key(|p| match p.level {
        0 => (
            0,
            (u64::MAX - p.timestamp_max).to_be_bytes().to_vec(),
            p.header.address,
        ),
        level => (level, p.key_min.clone(), 0),
    });
    parts
}

/// Model test: 1,000 cases (4 without `GRANITE_FULL`) of 1,000 ops against
/// a `BTreeMap` of the live parts: adds (refused with `Full` at the
/// limit), removes, key and range lookups
/// whose every result is compared, and checkpoints, after each of which the
/// manifest reloaded from the disk equals the one in memory and the model;
/// half the time the run goes on with the reloaded one, as after a restart.
#[test]
fn model_test_a_reload_equals_the_manifest_in_memory() {
    let seed = 0x3a71_fe57;
    println!("model test seed {seed:#x}");
    let cases = if full() { 1_000 } else { 4 };
    let pool = MessagePool::new(20);
    let (mut reloads, mut most) = (0, 0);
    for case in 0..cases {
        let mut random = draw(seed, case);
        let big = random.next_u64().is_multiple_of(2);
        let mut store = Store::new(seed ^ case, Faults::default(), &pool);
        let mut manifest = Manifest::new(PARTS_MAX);
        let mut model: BTreeMap<(u32, u8, u64), Part> = BTreeMap::new();
        for op in 1..=1_000u64 {
            store.grow().unwrap();
            match random.next_u64() % 16 {
                0..6 => {
                    for n in 0..1 + random.next_u64() % 40 {
                        let part = new_part(&manifest, &mut random, op, n, big);
                        if model.len() == PARTS_MAX {
                            assert_eq!(manifest.add(part), Err(Full), "case {case} op {op}");
                            break;
                        }
                        model.insert((part.tree, part.level, part.header.address), part.clone());
                        manifest.add(part).unwrap();
                    }
                }
                6..10 => {
                    for _ in 0..(random.next_u64() % 40).min(model.len() as u64) {
                        let at = (random.next_u64() % model.len() as u64) as usize;
                        let key = *model.keys().nth(at).unwrap();
                        manifest.remove(&model.remove(&key).unwrap());
                    }
                }
                10..12 => {
                    let tree = (random.next_u64() % 3) as u32;
                    let key = new_part(&manifest, &mut random, op, 0, big).key_min;
                    let mut found = Vec::new();
                    manifest.for_key(tree, &key, |p| found.push(p.clone()));
                    let expected =
                        newest_first(&model, tree, |p| p.key_min <= key && key <= p.key_max);
                    assert_eq!(
                        found.iter().collect::<Vec<_>>(),
                        expected,
                        "case {case} op {op}"
                    );
                }
                12..14 => {
                    let tree = (random.next_u64() % 3) as u32;
                    let range = new_part(&manifest, &mut random, op, 0, big);
                    let (min, max) = (range.key_min, range.key_max);
                    let mut found = Vec::new();
                    manifest.for_range(tree, &min, &max, |p| found.push(p.clone()));
                    let expected =
                        newest_first(&model, tree, |p| p.key_min <= max && min <= p.key_max);
                    assert_eq!(
                        found.iter().collect::<Vec<_>>(),
                        expected,
                        "case {case} op {op}"
                    );
                }
                _ if random.next_u64().is_multiple_of(2) => {
                    store.checkpoint(&mut manifest, op).unwrap();
                    let loaded = store.load(manifest.root()).expect("the log reads back");
                    assert!(loaded.parts().eq(manifest.parts()), "case {case} op {op}");
                    let by_key: BTreeMap<_, _> = loaded
                        .parts()
                        .map(|p| ((p.tree, p.level, p.header.address), p.clone()))
                        .collect();
                    assert!(by_key == model, "case {case} op {op}: the model");
                    assert_eq!(loaded.blocks(), manifest.blocks(), "case {case} op {op}");
                    reloads += 1;
                    most = most.max(manifest.blocks().len());
                    if random.next_u64().is_multiple_of(2) {
                        manifest = loaded;
                    }
                }
                _ => {}
            }
            assert_eq!(manifest.len(), model.len(), "case {case} op {op}");
        }
    }
    println!("{cases} cases of 1000 ops: {reloads} reloads, logs of up to {most} blocks");
}

/// Every block of a log of several blocks in turn: overwritten, the load
/// fails at it, naming its reference for repair, and yields no manifest,
/// even when every newer block read fine; written back, the load succeeds.
#[test]
fn a_block_that_fails_verification_is_reported_and_not_applied() {
    let pool = MessagePool::new(20);
    let mut store = Store::new(7, Faults::default(), &pool);
    let mut manifest = Manifest::new(PARTS_MAX);
    let mut random = SplitMix64(0xbad_b10c);
    for op in 1..=6 {
        store.grow().unwrap();
        for n in 0..150 {
            manifest
                .add(new_part(&manifest, &mut random, op, n, true))
                .unwrap();
        }
        store.checkpoint(&mut manifest, op).unwrap();
    }
    let blocks = manifest.blocks().to_vec();
    assert!(blocks.len() >= 6, "a log of {} blocks", blocks.len());
    let root = manifest.root();
    let mut tag = 100;
    let mut write = |store: &mut Store, address: u64, bytes: &[u8]| {
        let mut buffer = pool.acquire().unwrap();
        buffer.bytes_mut().unwrap()[..BLOCK_SIZE].copy_from_slice(bytes);
        let offset = (address - 1) * BLOCK_SIZE as u64;
        tag += 1;
        store
            .disk
            .write(tag, Zone::Grid, offset, BLOCK_SIZE as u32, buffer)
            .unwrap();
        assert!(store.disk.poll().is_some());
    };
    // The references of the log, newest first, as each block names the one before.
    let mut references = vec![root];
    while references.len() < blocks.len() {
        let reference = *references.last().unwrap();
        let block = store.read(reference, BlockType::Manifest).unwrap();
        let bytes = &block.bytes()[HEADER_SIZE..];
        references.push(granite_storage::grid::Reference {
            address: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            checksum: u128::from_le_bytes(bytes[8..24].try_into().unwrap()),
        });
    }
    for &reference in &references {
        let good =
            store.read(reference, BlockType::Manifest).unwrap().bytes()[..BLOCK_SIZE].to_vec();
        let mut bad = good.clone();
        bad[BLOCK_SIZE / 2] ^= 1;
        write(&mut store, reference.address, &bad);
        let failed = store.load(root).err().expect("the load fails");
        assert_eq!(failed, (reference, ReadError::Checksum));
        write(&mut store, reference.address, &good);
        let loaded = store.load(root).expect("the repaired log loads");
        assert!(loaded.parts().eq(manifest.parts()));
    }
    println!(
        "{} blocks, each corrupted and repaired in turn",
        references.len()
    );
}
