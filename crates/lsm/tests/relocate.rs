//! Relocatable and clipped parts (T1.3.10; document 01 section 4,
//! Relocatable parts). A part's data blocks are bound to the part's id and
//! their index, not to their address, so a part copied block by block to
//! other addresses with only its header rewritten reads the same; a block
//! of another part fails verification; and a part entered in the manifest
//! with a narrower key range shows only the rows inside it.
//!
//! Blocks are sealed and verified as the grid does (`grid::seal`,
//! `grid::verify`); a block verified once against a reference is not
//! checksummed again, as the block cache would serve it.
//! `GRANITE_SEED=<n> cargo test -p granite-lsm --test relocate` reruns a
//! seed.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{self, Excluded, Included, Unbounded};
use std::ops::RangeBounds;

use granite_base::constants::FORMAT;
use granite_columnar::codec::{Kind, Type};
use granite_columnar::part::{Header, Layout, Schema};
use granite_io::memory::SplitMix64;
use granite_lsm::compaction::Io;
use granite_lsm::manifest::{Manifest, Part};
use granite_lsm::part;
use granite_lsm::scan::{Scan, Step};
use granite_lsm::tree::{Tree, rows_limit};
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, HEADER_SIZE, ReadError, Reference};
use granite_storage::growth::GridSize;

type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
type Found = Vec<(Vec<u8>, Vec<u8>)>;

/// Bytes of a memtable; under Miri, which zeroes each arena byte by byte,
/// room for the 20 short rows a part has there.
const CAPACITY: u32 = if cfg!(miri) { 60_000 } else { 1_000_000 };
/// Blocks taken before a part is written, so that its addresses are at
/// least this: above any row count of a data block, and, with every value
/// byte at least 0x20 and every key's first byte at least 0x80, no eight
/// bytes of a data block that hold no address read as one of them.
const SKIP: usize = if cfg!(miri) { 64 } else { 5_000 };

/// The address after which copy `j` of a part lies: its little-endian
/// bytes end in four bytes 0x5a, which no data block holds after three
/// zeros (a row's key starts at 0x80 or above), so a copy's addresses do
/// not read as found in its data blocks either. A small power of two would:
/// a block's index and row count read as 2^40 when both are 0 and 1.
fn base(j: u64) -> u64 {
    0x5a5a_5a5a_0000_0000 | (j + 1) << 24
}

/// The schema of the tests' trees: one Bytes column, of the longest rows
/// [`build`] writes.
fn schema() -> Schema {
    let bytes = Type {
        kind: Kind::Bytes(60_000),
        nullable: false,
    };
    Schema::new(0, &[bytes], Layout::Row)
}

/// The row of [`schema`] whose column holds `raw`.
fn encoded(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    schema().table_row(&[Some(raw)], &mut out);
    out
}

/// A tree of rows of [`schema`] with memtables of `capacity` bytes.
fn new_tree(id: u32, capacity: u32) -> Tree {
    Tree::new(id, schema(), capacity, 4, rows_limit(&schema()))
}

/// Writes the flush of `tree` to `disk`, block by block.
fn flush(tree: &mut Tree, set: &mut FreeSet, disk: &mut Disk) {
    loop {
        let mut block = vec![0; BLOCK_SIZE];
        match tree.step(set, &mut block) {
            None => return,
            Some(Io::Chunk) => {}
            Some(Io::Write(address, kind)) => {
                let reference = disk.write(address, kind, block);
                tree.written(reference);
            }
            Some(Io::Read(..)) => unreachable!("a flush reads nothing"),
        }
    }
}

/// The grid zone of a test: whole blocks by address.
#[derive(Default)]
struct Disk {
    blocks: BTreeMap<u64, Vec<u8>>,
    verified: BTreeSet<(u64, u128)>,
}

impl Disk {
    fn write(&mut self, address: u64, kind: BlockType, mut block: Vec<u8>) -> Reference {
        let reference = grid::seal(address, kind, &mut block);
        assert!(self.blocks.insert(address, block).is_none(), "a new block");
        reference
    }

    /// The content of the block `reference` names, of type `kind`, once it
    /// passes every check of a grid read.
    fn read(&mut self, reference: Reference, kind: BlockType) -> &[u8] {
        let block = &self.blocks[&reference.address];
        if self
            .verified
            .insert((reference.address, reference.checksum))
        {
            assert_eq!(grid::verify(reference, kind, block), Ok(()));
        }
        &block[HEADER_SIZE..]
    }
}

fn seed() -> u64 {
    let seed = std::env::var("GRANITE_SEED").map_or(0x7131_0310, |s| s.parse().unwrap());
    println!("seed {seed}");
    seed
}

/// A random part of tree `tree`, flushed at the beat at `op` onto `disk`,
/// and its rows: many short rows in one data block, or now and then (never
/// under Miri) a few long ones over several.
fn build(random: &mut SplitMix64, disk: &mut Disk, tree: u32, op: u64) -> (Tree, Part, Rows) {
    let mut set = FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step));
    set.grown();
    for _ in 0..SKIP {
        set.acquire().unwrap();
    }
    let mut tree = new_tree(tree, CAPACITY);
    let long = !cfg!(miri) && random.next_u64().is_multiple_of(4);
    let count = if long {
        1 + random.next_u64() % 12
    } else {
        1 + random.next_u64() % if cfg!(miri) { 20 } else { 200 }
    };
    let mut rows = Rows::new();
    for _ in 0..count {
        let key = (random.next_u64() | 1 << 63).to_be_bytes().to_vec();
        let length = if long {
            20_000 + random.next_u64() % 40_000
        } else {
            1 + random.next_u64() % 300
        };
        let value = vec![0x20 + (random.next_u64() % 224) as u8; length as usize];
        tree.insert(&key, &encoded(&value), op).unwrap();
        rows.insert(key, value);
    }
    let mut manifest = Manifest::new(1);
    tree.beat(op, &mut set, &mut manifest).unwrap();
    flush(&mut tree, &mut set, disk);
    tree.beat(op + 4, &mut set, &mut manifest).unwrap();
    let part = manifest.parts().next().unwrap().clone();
    (tree, part, rows)
}

/// The blocks of `part` but its header, read from `disk`.
fn data(disk: &mut Disk, part: &Part) -> Vec<Reference> {
    let header = Header::decode(disk.read(part.header, BlockType::PartHeader));
    header.expect("a part header").blocks
}

/// Copies `part` to the addresses from `base` on, its data blocks byte for
/// byte and its header rewritten for their new addresses, and returns the
/// copy as the manifest would hold it, at `level`, showing `min..=max`.
fn relocate(disk: &mut Disk, part: &Part, base: u64, level: u8, min: &[u8], max: &[u8]) -> Part {
    let data = data(disk, part);
    let addresses: Vec<u64> = (1..=data.len() as u64).map(|i| base + i).collect();
    for (reference, &address) in data.iter().zip(&addresses) {
        let block = disk.blocks[&reference.address].clone();
        let copy = disk.write(address, BlockType::PartData, block);
        assert_eq!(
            copy.checksum, reference.checksum,
            "a data block is unchanged"
        );
    }
    let mut header = vec![0; BLOCK_SIZE];
    header[HEADER_SIZE..].copy_from_slice(disk.read(part.header, BlockType::PartHeader));
    part::relocate(&mut header[HEADER_SIZE..], &addresses).expect("a part header");
    Part {
        level,
        key_min: min.to_vec(),
        key_max: max.to_vec(),
        header: disk.write(base, BlockType::PartHeader, header),
        ..part.clone()
    }
}

/// Every row `scan` returns for `keys`, reading from `disk`.
fn scan(
    scan: &mut Scan,
    tree: &Tree,
    manifest: &Manifest,
    disk: &mut Disk,
    keys: (Bound<&[u8]>, Bound<&[u8]>),
) -> Found {
    scan.start(tree, manifest, keys, 0..=u64::MAX);
    let mut found = Found::new();
    loop {
        match scan.step(manifest) {
            // The column's value, after its slot.
            Step::Row(key, value) => found.push((key.to_vec(), value[8..].to_vec())),
            Step::Chunk => {}
            Step::Corrupt(error) => panic!("a part of the format: {error:?}"),
            Step::Read(reference, kind) => scan
                .read(manifest, disk.read(reference, kind))
                .expect("no checkpoint"),
            Step::End => return found,
            Step::Expired => unreachable!("no checkpoint"),
        }
    }
}

/// The rows of `model` within `keys` and inside one of `visible`.
fn expected(
    model: &Rows,
    keys: (Bound<&[u8]>, Bound<&[u8]>),
    visible: &[(Vec<u8>, Vec<u8>)],
) -> Found {
    model
        .iter()
        .filter(|(k, _)| keys.contains(k.as_slice()))
        .filter(|(k, _)| visible.iter().any(|(min, max)| min <= *k && *k <= max))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// Whether `block` holds any of `addresses` as eight little-endian bytes,
/// anywhere.
fn holds_any(block: &[u8], addresses: &[u64]) -> bool {
    block.windows(8).any(|w| {
        let value = u64::from_le_bytes(w.try_into().unwrap());
        addresses.contains(&value)
    })
}

/// Gate 3: no block of `part` but its header holds one of the part's own
/// addresses, and the header holds every data block's.
fn check_no_address_outside_the_header(disk: &mut Disk, part: &Part, case: u64) {
    let data = data(disk, part);
    let mut addresses: Vec<u64> = data.iter().map(|r| r.address).collect();
    addresses.push(part.header.address);
    for reference in &data {
        assert!(
            !holds_any(&disk.blocks[&reference.address], &addresses),
            "case {case}: the data block at {} holds an address of its part",
            reference.address
        );
    }
    let header = &disk.blocks[&part.header.address];
    for reference in &data {
        assert!(holds_any(header, &[reference.address]), "the extent map");
    }
}

/// A random key range: each bound absent, inclusive or exclusive, at a key
/// of `model` or anywhere.
fn range(random: &mut SplitMix64, model: &Rows) -> (Bound<Vec<u8>>, Bound<Vec<u8>>) {
    let keys: Vec<&Vec<u8>> = model.keys().collect();
    let bound = |random: &mut SplitMix64| {
        let key = match random.next_u64() % 2 {
            0 => keys[(random.next_u64() % keys.len() as u64) as usize].clone(),
            _ => (random.next_u64() | 1 << 63).to_be_bytes().to_vec(),
        };
        match random.next_u64() % 4 {
            0 => Unbounded,
            1 => Excluded(key),
            _ => Included(key),
        }
    };
    (bound(random), bound(random))
}

/// A point read: a key of `model` or, one time in four, any key.
fn point(random: &mut SplitMix64, model: &Rows) -> Vec<u8> {
    if random.next_u64().is_multiple_of(4) {
        return (random.next_u64() | 1 << 63).to_be_bytes().to_vec();
    }
    let n = random.next_u64() % model.len() as u64;
    model.keys().nth(n as usize).unwrap().clone()
}

fn borrow(keys: &(Bound<Vec<u8>>, Bound<Vec<u8>>)) -> (Bound<&[u8]>, Bound<&[u8]>) {
    (
        keys.0.as_ref().map(Vec::as_slice),
        keys.1.as_ref().map(Vec::as_slice),
    )
}

/// Gates 1, 3 and 4, a model test against a `BTreeMap`. Each case writes a
/// random part, then reads it with the same random point reads (three in
/// four) and range scans, at least 1,000 operations with its inserts,
/// three ways: as written; copied block by block to other addresses with
/// only its header rewritten, where every result must be the same; and as
/// one to three such copies in level 1 of a manifest, each clipped to a
/// random key range, the ranges disjoint, where only the rows inside them
/// may come back. The first case of every ten also scans the part's blocks,
/// as written and as copied, for the part's own addresses. The cases run
/// on four threads (one under Miri), each from its own generator, started
/// from the seed and the case number, so a seed gives the same cases
/// whichever thread runs them.
#[test]
fn copied_and_clipped_parts_read_as_their_model() {
    let (cases, operations): (u64, usize) = if cfg!(miri) { (1, 12) } else { (1_000, 1_000) };
    let threads = if cfg!(miri) { 1 } else { 4 };
    let seed = seed();
    let (reads, blocks) = std::thread::scope(|s| {
        let runs: Vec<_> = (0..threads)
            .map(|t| {
                s.spawn(move || {
                    (t..cases)
                        .step_by(threads as usize)
                        .map(|case| one_case(seed, case, operations))
                        .fold((0, 0), |(r, b), (rc, bc)| (r + rc, b + bc))
                })
            })
            .collect();
        runs.into_iter()
            .map(|run| run.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .fold((0, 0), |(r, b), (rc, bc)| (r + rc, b + bc))
    });
    println!("{cases} parts, {blocks} blocks, {reads} reads compared");
}

/// Case `case` of the model test of `seed`, its reads compared and the
/// blocks of its part.
fn one_case(seed: u64, case: u64, operations: usize) -> (u64, u64) {
    let mut random = SplitMix64(seed ^ case << 32);
    let mut reads = 0u64;
    let mut disk = Disk::default();
    let id = (random.next_u64() % 16) as u32;
    let op = 4 * (1 + random.next_u64() % 1_000);
    let (tree, part, model) = build(&mut random, &mut disk, id, op);
    let copy = relocate(&mut disk, &part, base(0), 0, &part.key_min, &part.key_max);
    let mut written = Manifest::new(1);
    written.add(part.clone()).unwrap();
    let mut copied = Manifest::new(1);
    copied.add(copy.clone()).unwrap();
    // Under Miri, where each 128 KiB block scanned costs seconds, the
    // address check runs natively only.
    if case.is_multiple_of(10) && !cfg!(miri) {
        check_no_address_outside_the_header(&mut disk, &part, case);
        check_no_address_outside_the_header(&mut disk, &copy, case);
    }
    let blocks = data(&mut disk, &part).len() as u64 + 1;

    // One to three disjoint visible ranges, from sorted random keys; one
    // under Miri, where each copy seals and verifies two more blocks.
    let ranges = if cfg!(miri) { 1 } else { 3 };
    let mut bounds: Vec<Vec<u8>> = (0..2 + 2 * (random.next_u64() % ranges))
        .map(|_| match random.next_u64() % 3 {
            0 => point(&mut random, &model),
            _ => (random.next_u64() | 1 << 63).to_be_bytes().to_vec(),
        })
        .collect();
    bounds.sort();
    bounds.dedup();
    if bounds.len() % 2 == 1 {
        bounds.pop();
    }
    let visible: Vec<(Vec<u8>, Vec<u8>)> = bounds
        .chunks(2)
        .filter(|b| b.len() == 2)
        .map(|b| (b[0].clone(), b[1].clone()))
        .collect();
    let mut clipped = Manifest::new(3);
    for (j, (min, max)) in visible.iter().enumerate() {
        let copy = relocate(&mut disk, &part, base(1 + j as u64), 1, min, max);
        clipped.add(copy).unwrap();
    }

    let all = [(Bound::Unbounded, Bound::Unbounded)];
    let whole = [(part.key_min.clone(), part.key_max.clone())];
    let mut scans = [(); 3].map(|()| Scan::new(&tree));
    for n in 0..operations.saturating_sub(model.len()) {
        let keys = if n == 0 {
            all[0].clone()
        } else if random.next_u64() % 4 < 3 {
            let key = point(&mut random, &model);
            (Included(key.clone()), Included(key))
        } else {
            range(&mut random, &model)
        };
        let keys = borrow(&keys);
        let as_written = scan(&mut scans[0], &tree, &written, &mut disk, keys);
        assert_eq!(as_written, expected(&model, keys, &whole), "case {case}");
        let as_copied = scan(&mut scans[1], &tree, &copied, &mut disk, keys);
        assert_eq!(as_copied, as_written, "case {case}: the copy differs");
        let as_clipped = scan(&mut scans[2], &tree, &clipped, &mut disk, keys);
        assert_eq!(
            as_clipped,
            expected(&model, keys, &visible),
            "case {case}: clipped to {visible:?}"
        );
        reads += 3;
    }
    (reads, blocks)
}

/// Gate 2: two parts of the same rows, written by two trees, have data
/// blocks of the same content and index; each verifies only where its own
/// part expects it, so a block of one placed where the other expects its
/// block fails, even with the same index. A part's own blocks swapped fail
/// too.
#[test]
fn a_block_of_another_part_fails_verification_even_with_the_same_index() {
    let mut disk = Disk::default();
    let mut a_rows = SplitMix64(7);
    let (_, a, rows) = build(&mut a_rows, &mut disk, 1, 4);
    let mut other = Disk::default();
    let mut b_rows = SplitMix64(7);
    let (_, b, same) = build(&mut b_rows, &mut other, 2, 4);
    assert_eq!(rows, same, "the same rows");
    let (a_data, b_data) = (data(&mut disk, &a), data(&mut other, &b));
    let a_block = &disk.blocks[&a_data[0].address];
    let b_block = &other.blocks[&b_data[0].address];
    assert_eq!(
        a_block[HEADER_SIZE..],
        b_block[HEADER_SIZE..],
        "the same content"
    );
    assert_eq!(a_block[28..32], b_block[28..32], "the same index");
    assert_eq!(
        grid::verify(b_data[0], BlockType::PartData, b_block),
        Ok(())
    );
    assert_eq!(
        grid::verify(b_data[0], BlockType::PartData, a_block),
        Err(ReadError::Mismatch)
    );
    // Moved to B's place: still A's block, and refused there.
    let mut moved = a_block.clone();
    let at = grid::seal(b_data[0].address, BlockType::PartData, &mut moved);
    assert_eq!(at.checksum, a_data[0].checksum);
    assert_eq!(
        grid::verify(b_data[0], BlockType::PartData, &moved),
        Err(ReadError::Mismatch)
    );
}

/// Gate 2, within a part: a part of several data blocks with its first two
/// swapped fails verification at both.
#[test]
fn swapped_blocks_of_one_part_fail_verification() {
    // Three rows of 60,000 bytes take two data blocks, a chunk of each but
    // the key chunk, and a memtable of 200,000 bytes, more than CAPACITY
    // under Miri.
    let mut tree = new_tree(0, 200_000);
    let mut set = FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step));
    set.grown();
    let mut manifest = Manifest::new(1);
    for key in [b"a", b"b", b"c"] {
        tree.insert(key, &encoded(&[0x41; 60_000]), 1).unwrap();
    }
    tree.beat(4, &mut set, &mut manifest).unwrap();
    let mut disk = Disk::default();
    flush(&mut tree, &mut set, &mut disk);
    tree.beat(8, &mut set, &mut manifest).unwrap();
    let part = manifest.parts().next().unwrap().clone();
    let data = data(&mut disk, &part);
    let header = Header::decode(disk.read(part.header, BlockType::PartHeader)).unwrap();
    assert_eq!(header.data_blocks, 2);
    let [first, second] = [0, 1].map(|i| disk.blocks[&data[i].address].clone());
    assert_eq!(first[16..24], second[16..24], "one part id");
    assert_eq!(
        grid::verify(data[0], BlockType::PartData, &second),
        Err(ReadError::Mismatch)
    );
    assert_eq!(
        grid::verify(data[1], BlockType::PartData, &first),
        Err(ReadError::Mismatch)
    );
}
