//! Parts that pass their blocks' checksums but break the format: scans,
//! compactions and point reads refuse them with an error, never a wrong
//! row and never a panic.

use std::collections::BTreeMap;
use std::ops::Bound;

use granite_base::checksum::checksum;
use granite_columnar::part::{Entry, Error, Header};
use granite_storage::cache::Cache;
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE};

use crate::compaction::Io;
use crate::lookup::{self, Lookup};
use crate::manifest::{Manifest, Part};
use crate::scan::{Scan, Step};
use crate::tree::Tree;
use crate::tree::tests::{Disk, drive, encoded, free_set, test_tree};

const INTERVAL: u64 = 4;
const PARTS: u64 = 2;

/// Rows of a part, keys of 520 bytes and values of 1,000: a few rows a
/// chunk, so a part of these rows has several of each sequence. Under Miri,
/// where the checksums of these bytes take most of the time, the fewest that
/// give two key chunks: a key chunk holds 62 keys.
const ROWS: u64 = if cfg!(miri) { 63 } else { 200 };

/// Rows enough for three chunks of each sequence, for the tests that change
/// the third: under Miri the fewest that give three key chunks.
const CHUNKS: u64 = if cfg!(miri) { 125 } else { 200 };
const KEY: usize = 520;

/// Rows as a scan returns them: each key and its values.
type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Key `n`: its number, then bytes of 0xff.
fn key(n: u64) -> Vec<u8> {
    let mut k = vec![0xff; KEY];
    k[..8].copy_from_slice(&n.to_be_bytes());
    k
}

struct Parts {
    tree: Tree,
    set: FreeSet,
    manifest: Manifest,
    disk: Disk,
    /// Each key's newest row, and the op of the last beat.
    model: BTreeMap<Vec<u8>, Vec<u8>>,
    op: u64,
}

/// Level 0 of a tree of parts of up to `rows` rows holds [`PARTS`] parts of
/// `rows` rows each, part `p` the keys of `p` modulo [`PARTS`], and no
/// compaction is started.
fn parts(rows: u64) -> Parts {
    let mut tree = test_tree(0, 1 << 23, rows);
    let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(100), Disk::new());
    let mut model = BTreeMap::new();
    let mut op = 0;
    for p in 0..PARTS {
        op = INTERVAL * (p + 1);
        for n in 0..rows {
            let row = encoded(&[(n + p) as u8; 1_000]);
            tree.insert(&key(PARTS * n + p), &row, op).unwrap();
            model.insert(key(PARTS * n + p), row);
        }
        tree.beat(op, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        tree.finish(&mut set, &mut manifest).unwrap();
    }
    assert_eq!(manifest.level(0, 0).count() as u64, PARTS);
    // Several chunks, so entries, in each sequence, at every size.
    for part in manifest.parts() {
        let h = Header::decode(&disk[&part.header.address].1[HEADER_SIZE..]).unwrap();
        assert!(
            h.key_chunks >= 2 && h.chunks.iter().all(|&c| c >= 2),
            "{h:?}"
        );
    }
    Parts {
        tree,
        set,
        manifest,
        disk,
        model,
        op,
    }
}

impl Parts {
    /// The oldest part, which the compaction out of level 0 takes.
    fn part(&self) -> Part {
        self.manifest.level(0, 0).next_back().unwrap().clone()
    }

    fn header(&self, part: &Part) -> Header {
        Header::decode(&self.disk[&part.header.address].1[HEADER_SIZE..]).unwrap()
    }

    fn put_header(&mut self, part: &Part, header: &Header) {
        let content = header.encode();
        let block = &mut self.disk.get_mut(&part.header.address).unwrap().1;
        block[HEADER_SIZE..][..content.len()].copy_from_slice(&content);
    }

    /// Entry `k` of `part`'s ordinal index, and where it is.
    fn entry(&self, part: &Part, k: u64) -> (Entry, u64, usize) {
        let h = self.header(part);
        let (b, at) = h.place(k);
        let address = h.blocks[b].address;
        let entry = h.entry(k, &self.disk[&address].1[HEADER_SIZE..]).unwrap();
        (entry, address, HEADER_SIZE + at)
    }

    fn put_entry(&mut self, part: &Part, k: u64, e: &Entry) {
        let (_, address, at) = self.entry(part, k);
        let block = &mut self.disk.get_mut(&address).unwrap().1;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&e.first.to_le_bytes());
        bytes.extend_from_slice(&e.rows.to_le_bytes());
        bytes.extend_from_slice(&e.block.to_le_bytes());
        bytes.extend_from_slice(&e.offset.to_le_bytes());
        bytes.extend_from_slice(&e.length.to_le_bytes());
        bytes.extend_from_slice(&e.checksum.to_le_bytes());
        block[at..at + bytes.len()].copy_from_slice(&bytes);
    }

    /// Changes the chunk of entry `k` of `part` with `f`, and the entry's
    /// checksum with it.
    fn change_chunk(&mut self, part: &Part, k: u64, f: impl FnOnce(&mut [u8])) {
        let (mut entry, _, _) = self.entry(part, k);
        let address = self.header(part).blocks[entry.block as usize].address;
        let block = &mut self.disk.get_mut(&address).unwrap().1;
        let chunk = &mut block[HEADER_SIZE + entry.offset as usize..][..entry.length as usize];
        f(chunk);
        entry.checksum = checksum(chunk);
        self.put_entry(part, k, &entry);
    }

    /// The rows a scan of the tree from `low` returns, and its error.
    fn scan(&self, low: Bound<&[u8]>) -> (Rows, Option<Error>) {
        let mut scan = Scan::new(&self.tree);
        scan.start(
            &self.tree,
            &self.manifest,
            (low, Bound::Unbounded),
            0..=u64::MAX,
        );
        let mut rows = Vec::new();
        loop {
            match scan.step(&self.manifest) {
                Step::Row(k, v) => rows.push((k.to_vec(), v.to_vec())),
                Step::Read(reference, _) => {
                    let content = &self.disk[&reference.address].1[HEADER_SIZE..];
                    scan.read(&self.manifest, content).unwrap();
                }
                Step::Chunk => {}
                Step::End => return (rows, None),
                Step::Corrupt(error) => return (rows, Some(error)),
                Step::Expired => panic!("no checkpoint"),
            }
        }
    }

    /// Starts the compaction out of level 0 and runs it to its end, its
    /// blocks read from and written to the disk unchecked: the first error.
    fn compact(&mut self) -> Result<(), Error> {
        self.tree
            .compact(self.op, &mut self.set, &self.manifest)
            .unwrap();
        assert!(self.tree.compacting());
        let mut block = vec![0; BLOCK_SIZE];
        loop {
            match self.tree.compact_step(&mut self.set, &mut block)? {
                None => return Ok(()),
                Some(Io::Chunk) => {}
                Some(Io::Read(reference, _)) => {
                    let content = &self.disk[&reference.address].1[HEADER_SIZE..];
                    self.tree.compact_read(&self.set, content)?;
                }
                Some(Io::Write(address, kind)) => {
                    let reference = granite_storage::grid::Reference {
                        address,
                        checksum: 0,
                    };
                    self.disk.insert(address, (kind, block.clone()));
                    self.tree.compact_written(reference);
                }
            }
        }
    }

    /// A point read of `k`.
    fn get(&self, k: &[u8]) -> Result<Option<Vec<u8>>, Error> {
        let mut lookup = Lookup::new(&self.tree, 1, 4);
        let mut cache = Cache::new(64);
        lookup.start(&self.manifest);
        lookup.add(&self.tree, &self.manifest, k);
        loop {
            let reads = match lookup.step(&self.manifest, &mut cache) {
                lookup::Step::Read(reads) => reads.to_vec(),
                lookup::Step::Busy => continue,
                lookup::Step::Done => return Ok(lookup.get(0).map(<[u8]>::to_vec)),
                lookup::Step::Corrupt(error) => return Err(error),
                lookup::Step::Expired => panic!("no checkpoint"),
            };
            for (j, (reference, _)) in reads.iter().enumerate() {
                let mut block = self.disk[&reference.address].1.clone();
                block[..16].copy_from_slice(&reference.checksum.to_le_bytes());
                lookup.read(&self.manifest, j, &block, &mut cache);
            }
        }
    }
}

#[test]
fn sound_parts_give_the_model() {
    let mut parts = parts(ROWS);
    let (rows, error) = parts.scan(Bound::Unbounded);
    assert_eq!(error, None);
    assert_eq!(rows, parts.model.clone().into_iter().collect::<Vec<_>>());
    let k = key(PARTS * (ROWS / 2));
    assert_eq!(parts.get(&k).unwrap().as_ref(), parts.model.get(&k));
    parts.compact().unwrap();
}

/// Two keys of a key chunk swapped.
#[test]
fn keys_out_of_order_are_refused() {
    let order = Error::Corrupt("a part's keys ascend");
    let swapped = || {
        let mut parts = parts(ROWS);
        let part = parts.part();
        parts.change_chunk(&part, 0, |chunk| {
            // Each key after its u16 length: swap the first two.
            let (a, b) = chunk[2..].split_at_mut(2 + KEY);
            a[..KEY].swap_with_slice(&mut b[..KEY]);
        });
        parts
    };
    let (_, error) = swapped().scan(Bound::Unbounded);
    assert_eq!(error, Some(order));
    assert_eq!(swapped().compact(), Err(order));
}

/// A part of more rows than its tree's parts hold.
#[test]
fn a_part_of_more_rows_than_the_tree_takes_is_refused() {
    let rows = Error::Corrupt("a part within its tree's rows and chunks");
    let mut parts = parts(ROWS);
    // The same tree, its parts of fewer rows.
    parts.tree = test_tree(0, 1 << 23, ROWS / 2);
    let (_, error) = parts.scan(Bound::Unbounded);
    assert_eq!(error, Some(rows));
    assert_eq!(parts.get(&key(0)), Err(rows));
    assert_eq!(parts.compact(), Err(rows));
}

/// A header of more entries than its rows take.
#[test]
fn a_header_of_more_chunks_than_its_rows_take_is_refused() {
    let parts = parts(ROWS);
    let mut header = parts.header(&parts.part());
    let schema = parts.tree.schema().clone();
    let size = (header.blocks.len() as u64 + 1) * BLOCK_SIZE as u64;
    crate::reader::check(&header, size, &schema, ROWS).unwrap();
    let most = schema.chunks_max(ROWS);
    header.chunks[0] += (most - header.entries() + 1) as u32;
    assert_eq!(
        crate::reader::check(&header, size, &schema, ROWS),
        Err(Error::Corrupt("a part within its tree's rows and chunks"))
    );
}

/// A key index entry that names a first key below its chunk's, inside the
/// chunk before: a scan from that key would skip the rest of that chunk.
#[test]
fn a_key_index_below_its_chunks_first_key_is_refused() {
    let mut parts = parts(CHUNKS);
    let part = parts.part();
    let header = parts.header(&part);
    assert!(header.key_chunks >= 3, "{} key chunks", header.key_chunks);
    // Entry 2's first key becomes the key of the row after chunk 1's first.
    let (one, _, _) = parts.entry(&part, 1);
    assert!(one.rows >= 2);
    let inside = key(PARTS * (one.first + 1));
    let address = header.blocks[header.data_blocks as usize].address;
    let block = &mut parts.disk.get_mut(&address).unwrap().1;
    let at = HEADER_SIZE + 4 + 2 * (2 + KEY) + 2;
    block[at..at + KEY].copy_from_slice(&inside);
    let refused = Error::Corrupt("a key index names its chunks' first keys");
    let (rows, error) = parts.scan(Bound::Included(&inside));
    assert_eq!(error, Some(refused));
    let model: Vec<_> = (parts.model.range(inside.clone()..))
        .take(rows.len())
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    assert_eq!(rows, model);
    assert_eq!(parts.get(&inside), Err(refused));
}

/// Two group chunks whose entries overlap by a row.
#[test]
fn overlapping_chunk_entries_are_refused() {
    let follow = Error::Corrupt("chunks follow each other");
    let overlapping = || {
        let mut parts = parts(CHUNKS);
        let part = parts.part();
        let header = parts.header(&part);
        let (base, count) = header.sequence(1);
        assert!(count >= 3, "{count} chunks");
        let (mut entry, _, _) = parts.entry(&part, base + 1);
        entry.first -= 1;
        parts.put_entry(&part, base + 1, &entry);
        parts
    };
    let parts = overlapping();
    let (rows, error) = parts.scan(Bound::Unbounded);
    assert_eq!(error, Some(follow));
    let model: Vec<_> = parts.model.clone().into_iter().take(rows.len()).collect();
    assert_eq!(rows, model, "no row of another's values");
    assert_eq!(overlapping().compact(), Err(follow));
}

/// A part of 2 blocks in the manifest, as a minimal part of older trees
/// was: its header is refused with a typed error.
#[test]
fn a_part_of_fewer_blocks_than_format_5_takes_is_refused() {
    let mut parts = parts(ROWS);
    let part = parts.part();
    parts.manifest.remove(&part);
    let small = Part {
        size: 2 * BLOCK_SIZE as u64,
        ..part
    };
    parts.manifest.add(small).unwrap();
    assert_eq!(
        parts.compact(),
        Err(Error::Corrupt("a header of its manifest entry's size"))
    );
}

/// A header that names, among the blocks a compaction releases unread, one
/// outside the grid or one the free set does not hold.
#[test]
fn a_header_naming_blocks_not_its_own_is_refused() {
    let own = Error::Corrupt("a part's blocks are its own");
    for outside in [true, false] {
        let mut parts = parts(ROWS);
        let part = parts.part();
        let mut header = parts.header(&part);
        let free = (1..).find(|&a| !parts.set.is_acquired(a)).unwrap();
        let address = if outside {
            parts.set.grid().blocks() + 1
        } else {
            free
        };
        header.blocks.last_mut().unwrap().address = address;
        parts.put_header(&part, &header);
        assert_eq!(parts.compact(), Err(own), "outside the grid: {outside}");
    }
}
