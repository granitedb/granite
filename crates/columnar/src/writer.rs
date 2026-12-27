//! The part writer of format version 5 (document 01 section 4), in steps:
//! one call encodes at most one chunk or hands out one block, so a flush or
//! a compaction that writes a part keeps its slices short. [`part::write`]
//! is a loop over it, so there is one encoder.
//!
//! The rows go in one pass for the keys and then one pass per group, each
//! in key order: [`Writer::key`] takes the next key and [`Writer::row`]
//! the next row's values of the group being written. Each returns false,
//! taking nothing, when the open chunk is full: [`Writer::seal`] encodes it
//! and packs it into the data block being filled. A data block that is
//! full waits for [`Writer::block`], which copies it out, numbered from 0;
//! after the last group the key index, ordinal index and filter blocks
//! follow, one per call, and then [`Writer::header`]. Every buffer is sized
//! when the writer is built, for parts of up to the rows it is built for,
//! so no step allocates.
//!
//! [`part::write`]: crate::part::write

use crate::codec::{Scratch, Type, encode_values_with};
use crate::filter::{self, LINE, LINES_PER_BLOCK, LINES_START};
use crate::part::{
    BLOCKS_MAX, CHUNK_ROWS_MAX, CHUNK_VERSION, CONTENT_SIZE, ENTRIES, ENTRY, Entry, Header,
    KEY_SIZE_MAX, LEVELS, Refused, Schema, TARGET, cell,
};
use granite_base::checksum::checksum;
use granite_storage::grid::Reference;

/// What the writer takes next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pass {
    /// The keys, ascending: [`Writer::key`].
    Keys,
    /// Each row's values of this group, in the keys' order: [`Writer::row`].
    Group(usize),
    /// No rows: the blocks are left to hand out, then the header.
    Blocks,
}

/// The work done since the writer was built: chunks encoded, and bytes of
/// keys and values taken, and keys' hashes a filter block visited, for
/// tests that bound a step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Work {
    pub chunks: u64,
    pub bytes: u64,
    pub hashes: u64,
}

/// No hash, at the end of a bucket's list.
const END: u32 = u32::MAX;

/// A null cell, in [`Writer`]'s cell ends.
const NULL: u32 = 1 << 31;

/// The open chunk and the pass's rows.
struct Open {
    /// Rows taken in this pass.
    taken: u64,
    /// The open chunk's rows and its plain size, and a key chunk's bytes or
    /// a group chunk's cells, row by row, each cell's end in `cells` (with
    /// [`NULL`] set for a null) in `ends`.
    rows: u32,
    plain: usize,
    cells: Vec<u8>,
    ends: Vec<u32>,
}

impl Open {
    fn clear(&mut self) {
        self.cells.clear();
        self.ends.clear();
        (self.rows, self.plain) = (0, 0);
    }
}

pub struct Writer {
    schema: Schema,
    /// Where each column starts in a row's values, and their width.
    offsets: Vec<usize>,
    width: usize,
    /// The group and the place in it of `_ts`, column 0.
    ts: (usize, usize),
    rows_max: u64,
    pass: Pass,
    open: Open,
    /// The chunk being encoded.
    chunk: Vec<u8>,
    /// The data block being filled; when `full`, it waits to be handed out
    /// and `waiting` holds the chunk that starts the next.
    block: Vec<u8>,
    full: bool,
    waiting: Vec<u8>,
    data_blocks: u32,
    /// Blocks handed out.
    handed: u32,
    entries: Vec<Entry>,
    /// The first key of each key chunk, each its length (`u16`) and bytes,
    /// and how far the key index blocks handed out have taken them.
    firsts: Vec<u8>,
    firsts_at: usize,
    /// Each key's hash, in buckets by their top bits as filter lines are
    /// (`heads` each bucket's last hash, `next` each hash's one before in
    /// its bucket), and the first bucket the next filter block reads: a
    /// filter block's keys lie in a run of buckets, so building it visits
    /// its own keys and those of the two buckets at its ends, not every
    /// key.
    hashes: Vec<u128>,
    next: Vec<u32>,
    heads: Vec<u32>,
    bucket: usize,
    header: Header,
    scratch: Scratch,
    work: Work,
}

impl Writer {
    /// A writer of parts of `schema` of at most `rows_max` rows.
    pub fn new(schema: Schema, rows_max: u64) -> Writer {
        assert!(rows_max > 0);
        schema.check().expect("a valid schema");
        let ts = (schema.groups.iter().enumerate())
            .find_map(|(g, group)| Some((g, group.iter().position(|&c| c == 0)?)))
            .expect("`_ts` in a group");
        let key_chunks = Schema::key_chunks_max(rows_max) as usize;
        let blocks = schema.blocks_max(rows_max).min(BLOCKS_MAX as u64) as usize;
        let header = Header::with_capacity(&schema, blocks);
        Writer {
            offsets: schema.offsets(),
            width: schema.width(),
            ts,
            rows_max,
            pass: Pass::Blocks,
            open: Open {
                taken: 0,
                rows: 0,
                plain: 0,
                cells: Vec::with_capacity(CONTENT_SIZE),
                // A cell takes a byte of a row's width at least, and a
                // group chunk's plain size is at most a block.
                ends: Vec::with_capacity(CONTENT_SIZE),
            },
            chunk: Vec::with_capacity(CONTENT_SIZE),
            block: Vec::with_capacity(CONTENT_SIZE),
            full: false,
            waiting: Vec::with_capacity(CONTENT_SIZE),
            data_blocks: 0,
            handed: 0,
            entries: Vec::with_capacity(schema.chunks_max(rows_max) as usize),
            firsts: Vec::with_capacity(key_chunks * (2 + KEY_SIZE_MAX)),
            firsts_at: 0,
            hashes: Vec::with_capacity(rows_max as usize),
            next: Vec::with_capacity(rows_max as usize),
            // Two buckets per filter block of the largest part, so one
            // spans less than a block.
            heads: vec![END; 2 * filter::lines(rows_max).div_ceil(LINES_PER_BLOCK as u64) as usize],
            bucket: 0,
            header,
            scratch: Scratch::with_capacity(CHUNK_ROWS_MAX.max(TARGET), CONTENT_SIZE),
            work: Work::default(),
            schema,
        }
    }

    /// Starts a part for `level`; the writer must have no part in progress
    /// but one whose header is written, or none.
    pub fn start(&mut self, level: u8) {
        assert!(level < LEVELS);
        self.pass = Pass::Keys;
        self.open.clear();
        self.open.taken = 0;
        (self.full, self.data_blocks, self.handed, self.firsts_at) = (false, 0, 0, 0);
        self.block.clear();
        self.waiting.clear();
        self.entries.clear();
        self.firsts.clear();
        self.hashes.clear();
        self.next.clear();
        self.heads.fill(END);
        self.bucket = 0;
        let h = &mut self.header;
        (h.level, h.rows, h.ts_min, h.ts_max, h.key_chunks) = (level, 0, u64::MAX, 0, 0);
        h.key_min.clear();
        h.key_max.clear();
        h.bytes.fill(0);
        h.chunks.fill(0);
        h.blocks.clear();
    }

    pub fn pass(&self) -> Pass {
        self.pass
    }

    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The header so far; its counts are whole once the pass is
    /// [`Pass::Blocks`].
    pub fn part(&self) -> &Header {
        &self.header
    }

    pub fn work(&self) -> Work {
        self.work
    }

    /// Whether a full data block waits for [`Writer::block`]; nothing more
    /// is sealed until it is handed out.
    pub fn full(&self) -> bool {
        self.full
    }

    /// Rows taken in this pass.
    pub fn taken(&self) -> u64 {
        self.open.taken
    }

    /// Whether the open chunk holds a row.
    pub fn open(&self) -> bool {
        self.open.rows > 0
    }

    /// Takes `key`, the next key, above every key before it; or returns
    /// false and takes nothing when the open key chunk is full.
    pub fn key(&mut self, key: &[u8]) -> bool {
        assert_eq!(self.pass, Pass::Keys);
        let o = &mut self.open;
        assert!(key.len() <= KEY_SIZE_MAX && o.taken < self.rows_max);
        if o.rows > 0 && o.cells.len() + 2 + key.len() > TARGET {
            return false;
        }
        let h = &mut self.header;
        assert!(o.taken == 0 || h.key_max[..] < *key, "keys ascend");
        let len = (key.len() as u16).to_le_bytes();
        if o.rows == 0 {
            self.firsts.extend_from_slice(&len);
            self.firsts.extend_from_slice(key);
        }
        o.cells.extend_from_slice(&len);
        o.cells.extend_from_slice(key);
        if o.taken == 0 {
            h.key_min.extend_from_slice(key);
        }
        h.key_max.clear();
        h.key_max.extend_from_slice(key);
        let hash = filter::hash(key);
        let b = filter::line(hash, self.heads.len() as u64) as usize;
        self.next.push(self.heads[b]);
        self.heads[b] = self.hashes.len() as u32;
        self.hashes.push(hash);
        (o.rows, o.taken) = (o.rows + 1, o.taken + 1);
        self.work.bytes += key.len() as u64;
        true
    }

    /// Takes the group's values of the next row, given as a row's values
    /// ([`part::write`](crate::part::write)'s rows): see [`Writer::row`].
    pub fn row_of(&mut self, values: &[u8]) -> Result<bool, Refused> {
        let Pass::Group(g) = self.pass else {
            panic!("a group's pass");
        };
        let Writer {
            schema,
            offsets,
            width,
            ts,
            open,
            header,
            work,
            ..
        } = self;
        let schema = &*schema;
        let cells = schema.groups[g].iter().map(|&c| {
            let c = usize::from(c);
            cell(schema.columns[c], offsets[c], *width, values)
        });
        take(schema, *ts, g, cells, open, header, work)
    }

    /// Takes the next row's values of the group being written, one per
    /// column of the group in its order: `None` for a null, else a
    /// fixed-width value without its flag byte, or a String or Bytes
    /// value's contents. Returns false and takes nothing when the open chunk
    /// is full. Refuses, and takes nothing, a value longer than its column's
    /// maximum or a String value that is not UTF-8.
    pub fn row<'v>(
        &mut self,
        cells: impl Iterator<Item = Option<&'v [u8]>> + Clone,
    ) -> Result<bool, Refused> {
        let Pass::Group(g) = self.pass else {
            panic!("a group's pass");
        };
        let s = &self.schema;
        take(
            s,
            self.ts,
            g,
            cells,
            &mut self.open,
            &mut self.header,
            &mut self.work,
        )
    }

    /// Encodes the open chunk, which holds a row, and packs it: into the
    /// data block being filled, or, if it does not fit, the block is full
    /// and the chunk starts the next. Refuses a part that needs more than
    /// [`BLOCKS_MAX`] blocks.
    pub fn seal(&mut self) -> Result<(), Refused> {
        assert!(self.open.rows > 0 && !self.full, "a row to seal, and room");
        self.chunk.clear();
        match self.pass {
            Pass::Keys => {
                self.chunk.extend_from_slice(&self.open.cells);
                self.header.key_chunks += 1;
            }
            Pass::Group(g) => {
                let Writer {
                    schema,
                    open:
                        Open {
                            rows: open,
                            plain,
                            cells,
                            ends,
                            ..
                        },
                    chunk,
                    scratch,
                    header,
                    ..
                } = self;
                let group = &schema.groups[g];
                let n = group.len();
                let cell = |i: usize| -> Option<&[u8]> {
                    let start = if i == 0 { 0 } else { ends[i - 1] & !NULL } as usize;
                    (ends[i] & NULL == 0).then(|| &cells[start..(ends[i] & !NULL) as usize])
                };
                chunk.push(CHUNK_VERSION);
                for (j, &c) in group.iter().enumerate() {
                    let at = chunk.len();
                    let values = (0..*open as usize).map(|r| cell(r * n + j));
                    encode_values_with(schema.column(c), values, scratch, chunk)?;
                    header.bytes[usize::from(c)] += (chunk.len() - at) as u64;
                }
                let head = 1 + group.iter().map(|&c| schema.column(c).ids()).sum::<usize>();
                // The chunk bounds of document 01 section 4.
                assert!(chunk.len() <= head + *plain);
                assert!(chunk.len() <= schema.chunk_max(g));
                header.chunks[g] += 1;
            }
            Pass::Blocks => unreachable!("no rows after the groups"),
        }
        let new = self.data_blocks == 0 || self.block.len() + self.chunk.len() > CONTENT_SIZE;
        if new {
            if self.data_blocks as usize == BLOCKS_MAX {
                return Err(Refused::TooLarge);
            }
            self.data_blocks += 1;
        }
        self.entries.push(Entry {
            first: self.open.taken - u64::from(self.open.rows),
            rows: self.open.rows,
            block: self.data_blocks - 1,
            offset: if new { 0 } else { self.block.len() as u32 },
            length: self.chunk.len() as u32,
            checksum: checksum(&self.chunk),
        });
        if new && self.data_blocks > 1 {
            self.full = true;
            std::mem::swap(&mut self.waiting, &mut self.chunk);
        } else {
            self.block.extend_from_slice(&self.chunk);
        }
        self.open.clear();
        self.work.chunks += 1;
        Ok(())
    }

    /// Ends the pass, sealing the open chunk if it holds a row: the keys'
    /// pass, with at least one key, or a group's, with a row of each key.
    /// After the last group the part's block counts are known, and a part
    /// of more than [`BLOCKS_MAX`] blocks is refused.
    pub fn end(&mut self) -> Result<(), Refused> {
        if self.open.rows > 0 {
            self.seal()?;
        }
        let groups = self.schema.groups.len();
        self.pass = match self.pass {
            Pass::Keys => {
                assert!(self.open.taken > 0, "a part has a row");
                self.header.rows = self.open.taken;
                Pass::Group(0)
            }
            Pass::Group(g) => {
                assert_eq!(self.open.taken, self.header.rows, "a row of each key");
                if g + 1 < groups {
                    Pass::Group(g + 1)
                } else {
                    return self.finish();
                }
            }
            Pass::Blocks => panic!("the groups are written"),
        };
        self.open.taken = 0;
        Ok(())
    }

    fn finish(&mut self) -> Result<(), Refused> {
        self.pass = Pass::Blocks;
        let (mut blocks, mut used, mut at) = (0u32, 0, 0);
        while at < self.firsts.len() {
            let len = 2 + usize::from(u16::from_le_bytes([self.firsts[at], self.firsts[at + 1]]));
            if blocks == 0 || used + len > CONTENT_SIZE {
                (blocks, used) = (blocks + 1, 4);
            }
            (used, at) = (used + len, at + len);
        }
        let h = &mut self.header;
        h.data_blocks = self.data_blocks;
        h.key_index_blocks = blocks;
        h.ordinal_index_blocks = self.entries.len().div_ceil(ENTRIES) as u32;
        h.filter_blocks = filter::lines(h.rows).div_ceil(LINES_PER_BLOCK as u64) as u32;
        if self.total() > BLOCKS_MAX as u32 {
            return Err(Refused::TooLarge);
        }
        Ok(())
    }

    /// Blocks of the part besides its header, once its rows are all taken.
    fn total(&self) -> u32 {
        let h = &self.header;
        h.data_blocks + h.key_index_blocks + h.ordinal_index_blocks + h.filter_blocks
    }

    /// Copies the next block that is ready into `content`, a block's
    /// content, and returns its number; `None` when no block is ready: a
    /// full data block, and once the groups are written every block left.
    pub fn block(&mut self, content: &mut [u8]) -> Option<u32> {
        assert_eq!(content.len(), CONTENT_SIZE);
        let index = self.handed;
        if self.full || (self.pass == Pass::Blocks && index < self.data_blocks) {
            content[..self.block.len()].copy_from_slice(&self.block);
            content[self.block.len()..].fill(0);
            self.block.clear();
            if self.full {
                self.block.extend_from_slice(&self.waiting);
                self.waiting.clear();
                self.full = false;
            }
            self.handed += 1;
            return Some(index);
        }
        if self.pass != Pass::Blocks || index == self.total() {
            return None;
        }
        let h = &self.header;
        let key_index = h.data_blocks + h.key_index_blocks;
        let ordinal = key_index + h.ordinal_index_blocks;
        content.fill(0);
        if index < key_index {
            let (mut count, mut used) = (0u32, 4);
            while self.firsts_at < self.firsts.len() {
                let at = self.firsts_at;
                let len =
                    2 + usize::from(u16::from_le_bytes([self.firsts[at], self.firsts[at + 1]]));
                if used + len > CONTENT_SIZE {
                    break;
                }
                content[used..used + len].copy_from_slice(&self.firsts[at..at + len]);
                (count, used, self.firsts_at) = (count + 1, used + len, at + len);
            }
            assert!(count > 0);
            content[..4].copy_from_slice(&count.to_le_bytes());
        } else if index < ordinal {
            let j = (index - key_index) as usize;
            let entries = &self.entries[j * ENTRIES..((j + 1) * ENTRIES).min(self.entries.len())];
            for (e, out) in entries.iter().zip(content.chunks_mut(ENTRY)) {
                out[..8].copy_from_slice(&e.first.to_le_bytes());
                out[8..12].copy_from_slice(&e.rows.to_le_bytes());
                out[12..16].copy_from_slice(&e.block.to_le_bytes());
                out[16..20].copy_from_slice(&e.offset.to_le_bytes());
                out[20..24].copy_from_slice(&e.length.to_le_bytes());
                out[24..40].copy_from_slice(&e.checksum.to_le_bytes());
            }
        } else {
            let j = u64::from(index - ordinal);
            let (lines, end) = (filter::lines(h.rows), (j + 1) * LINES_PER_BLOCK as u64);
            let buckets = self.heads.len() as u128;
            // The least hash of bucket `b`; a hash's line and its bucket both
            // grow with its top 64 bits.
            let least = |b: usize| ((b as u128) << 64).div_ceil(buckets) << 64;
            while self.bucket < self.heads.len() && filter::line(least(self.bucket), lines) < end {
                let mut i = self.heads[self.bucket];
                while i != END {
                    let hash = self.hashes[i as usize];
                    let line = filter::line(hash, lines);
                    if line / LINES_PER_BLOCK as u64 == j {
                        let at = LINES_START + LINE * (line % LINES_PER_BLOCK as u64) as usize;
                        let line = (&mut content[at..at + LINE]).try_into().expect("a line");
                        filter::insert(line, hash);
                    }
                    self.work.hashes += 1;
                    i = self.next[i as usize];
                }
                // A bucket whose greatest hash is past the block is read
                // again for the next.
                let next = self.bucket + 1;
                let greatest = match next < self.heads.len() {
                    true => least(next) - (1 << 64),
                    false => u128::MAX,
                };
                if filter::line(greatest, lines) >= end {
                    break;
                }
                self.bucket = next;
            }
        }
        self.handed += 1;
        Some(index)
    }

    /// The grid wrote the block handed out next in order as `reference`.
    pub fn written(&mut self, reference: Reference) {
        assert!(self.header.blocks.len() < self.handed as usize);
        self.header.blocks.push(reference);
    }

    /// Writes the header block's content into `content`, once every other
    /// block is handed out and written.
    pub fn header(&mut self, content: &mut [u8]) {
        assert!(self.pass == Pass::Blocks && self.handed == self.total());
        self.header.encode_into(content);
    }
}

/// [`Writer::row`] of group `g` of `s`, whose `_ts` is at `ts`.
fn take<'v>(
    s: &Schema,
    ts: (usize, usize),
    g: usize,
    cells: impl Iterator<Item = Option<&'v [u8]>> + Clone,
    o: &mut Open,
    h: &mut Header,
    work: &mut Work,
) -> Result<bool, Refused> {
    assert!(o.taken < h.rows, "a row of each key");
    let group = &s.groups[g];
    let mut size = s.group_width(group);
    for (&c, v) in group.iter().zip(cells.clone()) {
        let ty = s.column(c);
        check(ty, v)?;
        if ty.max().is_some() {
            size += v.map_or(0, <[u8]>::len);
        }
    }
    let next = o.plain + size;
    let head = 1 + group.iter().map(|&c| s.column(c).ids()).sum::<usize>();
    let fits = if group.len() == 1 {
        (o.rows as usize) < CHUNK_ROWS_MAX && head + next <= CONTENT_SIZE
    } else {
        next <= TARGET
    };
    if o.rows > 0 && !fits {
        return Ok(false);
    }
    for (j, v) in cells.enumerate() {
        if let Some(v) = v {
            o.cells.extend_from_slice(v);
        }
        o.ends
            .push(o.cells.len() as u32 | if v.is_none() { NULL } else { 0 });
        work.bytes += v.map_or(0, <[u8]>::len) as u64;
        if (g, j) == ts {
            let ts = u64::from_le_bytes(v.expect("a `_ts`").try_into().expect("8 bytes"));
            (h.ts_min, h.ts_max) = (h.ts_min.min(ts), h.ts_max.max(ts));
        }
    }
    (o.rows, o.taken, o.plain) = (o.rows + 1, o.taken + 1, next);
    Ok(true)
}

/// Refuses a value of `ty` longer than its maximum or a String value that
/// is not UTF-8, and checks a fixed-width value's width.
fn check(ty: Type, value: Option<&[u8]>) -> Result<(), Refused> {
    let Some(v) = value else {
        assert!(ty.nullable, "a null in a column that is not nullable");
        return Ok(());
    };
    match ty.max() {
        None => assert_eq!(v.len(), ty.width() - usize::from(ty.nullable)),
        Some(max) if v.len() as u64 > u64::from(max) => return Err(Refused::TooLong),
        Some(_) if matches!(ty.kind, crate::codec::Kind::String(_)) => {
            std::str::from_utf8(v).map_err(|_| Refused::NotUtf8)?;
        }
        Some(_) => {}
    }
    Ok(())
}
