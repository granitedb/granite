//! The gates of T1.3.8, partial block reads (document 01 section 4, Read
//! paths): a point read reads only the sectors of the chunks it needs, a
//! bit flip inside a chunk is caught by the chunk's checksum and one
//! outside it is left to the block's, and a chunk whose block fails too is
//! reported for repair with no data. The fuzz gate is
//! `fuzz/fuzz_targets/chunk_read.rs`; the report of bytes per point lookup
//! is `bytes_per_point_lookup` below.

#[path = "common/device.rs"]
mod device;

use device::{Device, Fault, entries, install, read};
use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_columnar::codec::Type;
use granite_columnar::part::{Entry, Error, Layout, Part, Rows, Schema, TARGET, write};
use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_storage::grid::{BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, ReadError};

const SECTOR: u64 = FORMAT.sector_size;

/// `count` rows of `schema`, keys ascending, values random.
fn rows(schema: &Schema, count: u64, seed: u64) -> Rows {
    let mut random = SplitMix64(seed);
    (0..count)
        .map(|i| {
            let mut key = format!("key{i:08}").into_bytes();
            key.extend((0..random.next_u64() % 24).map(|_| random.next_u64() as u8));
            let values = (0..schema.width()).map(|_| random.next_u64() as u8);
            (key, values.collect())
        })
        .collect()
}

fn part(schema: &Schema, rows: &Rows) -> Part {
    let borrowed: Vec<(&[u8], &[u8])> = rows.iter().map(|(k, v)| (&k[..], &v[..])).collect();
    write(schema, 3, &borrowed).expect("the rows fit a part")
}

/// The most a read of `entry`'s chunk may read: its length rounded up to
/// sectors, and one sector more.
fn bound(entry: &Entry) -> u64 {
    u64::from(entry.length).div_ceil(SECTOR) * SECTOR + SECTOR
}

/// A part on a device, ready for point reads.
struct Fixture {
    rows: Rows,
    part: Part,
    entries: Vec<Entry>,
    device: Device,
    grid: Grid,
    pool: MessagePool,
}

impl Fixture {
    fn new(schema: Schema, count: u64) -> Fixture {
        let rows = rows(&schema, count, count);
        let mut part = part(&schema, &rows);
        let pool = MessagePool::new(2);
        let (device, grid) = install(&mut part, &pool);
        let entries = entries(&part);
        Fixture {
            rows,
            part,
            entries,
            device,
            grid,
            pool,
        }
    }

    /// The index of the entry of sequence `s` (0 the keys, then each group
    /// from 1) whose chunk holds row `row`.
    fn find(&self, s: usize, row: u64) -> usize {
        let h = &self.part.header;
        let counts: Vec<u32> = [h.key_chunks].iter().chain(&h.chunks).copied().collect();
        let first = counts[..s].iter().map(|&c| c as usize).sum::<usize>();
        (first..first + counts[s] as usize)
            .find(|&k| {
                let e = &self.entries[k];
                e.first <= row && row < e.first + u64::from(e.rows)
            })
            .expect("a chunk holds the row")
    }

    /// Reads chunk `k` and checks that it took one device read, of only its
    /// sectors; returns the chunk's bytes and the bytes read.
    fn read_alone(&mut self, k: usize) -> (Vec<u8>, u64) {
        let e = self.entries[k];
        self.device.reads.clear();
        let (buffer, range) = read(
            &mut self.device,
            &mut self.grid,
            &self.pool,
            &self.part.header,
            e,
        )
        .expect("the chunk reads");
        let chunk = buffer.bytes()[range].to_vec();
        let block = (u64::from(e.block)) * BLOCK_SIZE as u64;
        let start = (HEADER_SIZE as u64 + u64::from(e.offset)) / SECTOR * SECTOR;
        assert_eq!(self.device.reads.len(), 1, "one device read");
        let (offset, len) = self.device.reads[0];
        assert_eq!(offset, block + start, "from the chunk's first sector");
        assert!(
            u64::from(len) <= bound(&e),
            "{len} bytes for a chunk of {}",
            e.length
        );
        assert!(
            offset + u64::from(len) >= block + HEADER_SIZE as u64 + u64::from(e.offset + e.length)
        );
        (chunk, u64::from(len))
    }

    /// A point read of the row with key `key`: the key chunk, then the
    /// chunk of each group in `groups`, each checked against the row as
    /// written. Returns the bytes read.
    fn point_read(&mut self, row: u64, groups: &[usize]) -> u64 {
        let key = self.rows[row as usize].0.clone();
        let k = self.find(0, row);
        let (chunk, mut bytes) = self.read_alone(k);
        let (mut at, mut ordinal) = (0, self.entries[k].first);
        loop {
            let len = usize::from(u16::from_le_bytes([chunk[at], chunk[at + 1]]));
            if chunk[at + 2..at + 2 + len] == key[..] {
                break;
            }
            (at, ordinal) = (at + 2 + len, ordinal + 1);
        }
        assert_eq!(ordinal, row, "the key chunk gives the row's ordinal");

        let s = self.part.header.schema.clone();
        let offsets: Vec<usize> = (0..s.columns.len())
            .map(|c| s.columns[..c].iter().map(|t| t.width()).sum())
            .collect();
        for &g in groups {
            let k = self.find(1 + g, row);
            let (chunk, read) = self.read_alone(k);
            bytes += read;
            let e = self.entries[k];
            let r = (row - e.first) as usize;
            for &c in &s.groups[g] {
                let w = s.columns[usize::from(c)].width();
                let column = self.part.header.column(g, c, e.rows, &chunk).unwrap();
                let mut value = Vec::new();
                assert!(column.get(r, &mut value).unwrap());
                let at = offsets[usize::from(c)];
                assert_eq!(value, self.rows[row as usize].1[at..at + w]);
            }
        }
        bytes
    }

    /// Flips bit `bit` of the device's copy of block `block`, header
    /// included.
    fn flip(&mut self, block: u32, bit: usize) {
        self.device.zone[block as usize * BLOCK_SIZE + bit / 8] ^= 1 << (bit % 8);
    }

    /// Reads chunk `k` through the grid's chunk read alone, with no
    /// fallback.
    fn chunk_event(&mut self, k: usize) -> Result<(), ReadError> {
        let e = self.entries[k];
        let reference = self.part.header.blocks[e.block as usize];
        let start = HEADER_SIZE + e.offset as usize;
        let buffer = self.pool.acquire().expect("a free buffer");
        self.grid
            .read_chunk(
                &mut self.device,
                reference,
                start,
                e.length as usize,
                e.checksum,
                buffer,
            )
            .expect("room");
        let Event::Chunk {
            reference: r,
            result,
        } = self.grid.complete(self.device.poll())
        else {
            panic!("a chunk read completes as a chunk read")
        };
        assert_eq!(r, reference);
        result.map(drop)
    }

    /// Reads the whole block `block` through the grid.
    fn block_event(&mut self, block: u32) -> Result<(), ReadError> {
        let reference = self.part.header.blocks[block as usize];
        let buffer = self.pool.acquire().expect("a free buffer");
        self.grid
            .read(&mut self.device, reference, BlockType::PartData, buffer)
            .expect("room");
        let Event::Read { result, .. } = self.grid.complete(self.device.poll()) else {
            panic!("a block read completes as a read")
        };
        result.map(drop)
    }
}

/// Twelve columns of 1 to 64 bytes in one group, 3,000 rows: several data
/// blocks of chunks at every alignment.
fn row_fixture() -> Fixture {
    let widths: Vec<Type> = (0..12).map(|c| Type::fixed(1 + (c * 23 % 64))).collect();
    Fixture::new(Schema::new(1, &widths, Layout::Row), 3_000)
}

#[test]
fn a_point_read_reads_only_the_sectors_of_its_chunks() {
    let mut f = row_fixture();
    assert!(f.part.header.data_blocks > 1);
    for row in 0..f.rows.len() as u64 {
        // The key chunk and the row's chunk, each at most 64 KiB.
        let bytes = f.point_read(row, &[0]);
        assert!(
            bytes <= 2 * (2 * TARGET as u64 + 2 * SECTOR),
            "{bytes} bytes"
        );
    }
}

/// A chunk in the middle of a block, not starting or ending on a sector
/// boundary, so its sectors also hold bytes of other chunks.
fn middle_chunk(f: &Fixture) -> usize {
    (0..f.entries.len())
        .find(|&k| {
            let e = &f.entries[k];
            let start = HEADER_SIZE as u64 + u64::from(e.offset);
            e.block == 0
                && !start.is_multiple_of(SECTOR)
                && !(start + u64::from(e.length)).is_multiple_of(SECTOR)
                && start > SECTOR
                && start + u64::from(e.length) + SECTOR < BLOCK_SIZE as u64
        })
        .expect("such a chunk")
}

#[test]
fn a_bit_flip_inside_the_chunk_is_detected_at_10_000_random_positions() {
    let mut f = row_fixture();
    let k = middle_chunk(&f);
    let e = f.entries[k];
    let first = (HEADER_SIZE + e.offset as usize) * 8;
    let mut random = SplitMix64(0x5eed_0138);
    for _ in 0..10_000 {
        let bit = first + (random.next_u64() % (u64::from(e.length) * 8)) as usize;
        f.flip(e.block, bit);
        assert_eq!(f.chunk_event(k), Err(ReadError::Checksum), "bit {bit}");
        f.flip(e.block, bit);
    }
    assert_eq!(f.chunk_event(k), Ok(()));
}

#[test]
fn a_bit_flip_outside_the_chunk_passes_its_read_and_fails_the_block() {
    let mut f = row_fixture();
    let k = middle_chunk(&f);
    let e = f.entries[k];
    let start = HEADER_SIZE + e.offset as usize;
    let end = start + e.length as usize;
    let sector = SECTOR as usize;
    // In the block header, in the chunk's first and last sectors but
    // outside it, in the sectors before and after them, and the last bit.
    let mut bits = vec![
        0,
        HEADER_SIZE * 8 - 1,
        (start - 1) * 8,
        end * 8,
        (start / sector * sector) * 8,
        (end.div_ceil(sector) * sector) * 8 - 1,
        (start / sector * sector) * 8 - 1,
        (end.div_ceil(sector) * sector) * 8,
        BLOCK_SIZE * 8 - 1,
    ];
    let mut random = SplitMix64(0x5eed_0139);
    while bits.len() < 1_000 {
        let bit = (random.next_u64() % (BLOCK_SIZE as u64 * 8)) as usize;
        if !(start * 8..end * 8).contains(&bit) {
            bits.push(bit);
        }
    }
    let chunk = f.read_alone(k).0;
    for bit in bits {
        f.flip(e.block, bit);
        assert_eq!(f.read_alone(k).0, chunk, "bit {bit}");
        assert_eq!(
            f.block_event(e.block),
            Err(ReadError::Checksum),
            "bit {bit}"
        );
        f.flip(e.block, bit);
    }
    assert_eq!(f.block_event(e.block), Ok(()));
}

#[test]
fn a_chunk_whose_block_fails_too_is_reported_for_repair_with_no_data() {
    let mut f = row_fixture();
    let k = middle_chunk(&f);
    let e = f.entries[k];
    let reference = f.part.header.blocks[e.block as usize];
    let header = f.part.header.clone();
    let try_read = |f: &mut Fixture, faults: &[Option<Fault>]| {
        f.device.reads.clear();
        f.device.faults = faults.iter().copied().collect();
        let result = read(&mut f.device, &mut f.grid, &f.pool, &header, e);
        assert!(f.device.faults.is_empty(), "every fault was used");
        result.map(|(buffer, range)| buffer.bytes()[range].to_vec())
    };
    let chunk = try_read(&mut f, &[]).expect("the chunk reads");
    assert_eq!(f.device.reads.len(), 1);

    // A bit flip in the chunk is on the device, so the block fails too.
    let bit = (HEADER_SIZE + e.offset as usize + e.length as usize / 2) * 8;
    f.flip(e.block, bit);
    assert_eq!(try_read(&mut f, &[]), Err(Error::Repair(reference)));
    assert_eq!(f.device.reads.len(), 2);
    assert_eq!(
        f.device.reads[1].1 as usize, BLOCK_SIZE,
        "then the whole block"
    );
    f.flip(e.block, bit);

    // Two failed device reads.
    let error = Some(Fault::Error);
    assert_eq!(
        try_read(&mut f, &[error, error]),
        Err(Error::Repair(reference))
    );
    // A misdirected read and then a failed one.
    let away = Some(Fault::Misdirect(40));
    assert_eq!(
        try_read(&mut f, &[away, error]),
        Err(Error::Repair(reference))
    );
    // A whole block read misdirected to another block.
    assert_eq!(
        try_read(&mut f, &[error, away]),
        Err(Error::Repair(reference))
    );

    // A chunk read that failed alone: the block holds the chunk.
    assert_eq!(try_read(&mut f, &[error]).as_ref(), Ok(&chunk));
    assert_eq!(try_read(&mut f, &[away]).as_ref(), Ok(&chunk));
    assert_eq!(f.device.reads.len(), 2);

    // An entry whose checksum is not its chunk's, in a sound block: the part
    // was written so, and no repair helps.
    let wrong = Entry {
        checksum: checksum(b"another chunk"),
        ..e
    };
    f.device.reads.clear();
    let result = read(&mut f.device, &mut f.grid, &f.pool, &f.part.header, wrong).map(drop);
    assert_eq!(result, Err(Error::Checksum));
    assert_eq!(f.device.reads.len(), 2);
}

/// The report of T1.3.8: bytes read by a point lookup that misses every
/// cache but the index blocks, for the three layouts, whole row and three
/// columns, against reading whole blocks. Run with `--ignored --nocapture`;
/// the output is in bench/results/t1-3-8-bytes-per-point-lookup.md.
#[test]
#[ignore = "a report: run it in the release profile"]
fn bytes_per_point_lookup() {
    println!(
        "| Columns | Layout | Columns read | Chunk reads | Bytes read: min | mean | max | One whole block per chunk |"
    );
    println!("|---|---|---|---|---|---|---|---|");
    for columns in [20u16, 50, 100] {
        // About 1 KiB a row, `_ts` included, as in T1.3.7.
        let widths = vec![Type::fixed(1_016 / columns); usize::from(columns)];
        let layouts = [
            ("row", Layout::Row),
            ("columnar", Layout::Columnar),
            (
                "groups (5 hot, rest cold)",
                Layout::Groups(vec![(0..5).collect(), (5..columns).collect()]),
            ),
        ];
        for (name, layout) in layouts {
            let schema = Schema::new(1, &widths, layout);
            let mut f = Fixture::new(schema.clone(), 20_000);
            // The groups holding the whole row, and those holding `_ts` and
            // the first three table columns.
            let whole: Vec<usize> = (0..schema.groups.len()).collect();
            let mut three: Vec<usize> = (0..=3)
                .map(|c| {
                    schema
                        .groups
                        .iter()
                        .position(|g| g.contains(&c))
                        .expect("a group")
                })
                .collect();
            three.dedup();
            for (read, groups) in [("all", whole), ("`_ts` and 3", three)] {
                let mut random = SplitMix64(u64::from(columns));
                let (mut min, mut max, mut sum, samples) = (u64::MAX, 0, 0, 200);
                for _ in 0..samples {
                    let bytes = f.point_read(random.next_u64() % f.rows.len() as u64, &groups);
                    (min, max, sum) = (min.min(bytes), max.max(bytes), sum + bytes);
                }
                println!(
                    "| {columns} | {name} | {read} | {} | {min} | {} | {max} | {} |",
                    1 + groups.len(),
                    sum / samples,
                    (1 + groups.len()) * BLOCK_SIZE
                );
            }
        }
    }
}
