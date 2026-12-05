//! The part format (document 01 section 4, Part format), version 3: the
//! rows of a part in key order, their keys in key chunks and their columns
//! in column groups, each group cut into chunks of consecutive rows, and a
//! header block that describes the part and lists its blocks.
//!
//! A part's blocks, after the header, are numbered from 0 in this order:
//! the data blocks, which hold every chunk (the key chunks, then each
//! group's chunks in group order) packed in that order, a chunk never split;
//! the key index blocks, which hold the first key of each key chunk; and the
//! ordinal index blocks, which hold one fixed-size entry per chunk in the
//! same order: its first row ordinal, its rows, and its block, offset,
//! length and checksum. Blocks refer to each other by these numbers; only
//! the header holds grid references, the extent map from number to address.
//! Each of these blocks is a part block of the grid, whose header holds the
//! part's id and the block's number instead of its address, so the part
//! moves to other addresses with only its header rewritten (Relocatable
//! parts). Every field is little-endian and every
//! unused byte is zero. A group's chunk is a header version byte, then each
//! column of the group in the group's order, its values for the chunk's
//! rows encoded by [`crate::codec`]: a codec id, its parameters, its data.
//!
//! The reader works on block contents (after the grid header) as the grid
//! verified them, and still trusts nothing in them: every field it uses is
//! checked, and a part that breaks a rule is refused with an [`Error`].

use crate::codec::{self, Column};
use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_lsm::manifest::{KEY_SIZE_MAX, LEVELS};
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE, Reference};

/// The part format version this code writes and reads.
pub const VERSION: u16 = 3;
/// The version of a group chunk's header, its first byte.
pub const CHUNK_VERSION: u8 = 1;
/// Bytes of a block's content, after the grid header.
pub const CONTENT_SIZE: usize = BLOCK_SIZE - HEADER_SIZE;
/// Byte target of a chunk of a multi-column group.
pub const TARGET: usize = FORMAT.chunk_size_target as usize;
/// Most rows in a chunk of a single-column group.
pub const CHUNK_ROWS_MAX: usize = FORMAT.chunk_rows_max as usize;
/// Most columns in a part: a table's columns and `_ts`.
pub const COLUMNS_MAX: usize = FORMAT.columns_per_table_max as usize + 1;
/// Most bytes of a row, `_ts` included, and of a group chunk's header for
/// all its columns (a version byte and a codec id per column), so that a
/// chunk of one row of a multi-column group stays within twice the target.
pub const WIDTH_MAX: usize = 2 * TARGET;
/// Bytes of the header before its keys.
const FIXED: usize = 64;
/// Bytes of the largest header without its references: the fixed fields,
/// two longest keys, and every column (width and statistic) in a group of
/// its own.
const HEADER_MAX: usize = FIXED + 2 * KEY_SIZE_MAX + COLUMNS_MAX * (10 + 6 + 2);
/// Most blocks of a part besides its header: as many references as the
/// largest header has room for.
pub const BLOCKS_MAX: usize = (CONTENT_SIZE - HEADER_MAX) / 24;
/// Bytes of an ordinal index entry.
const ENTRY: usize = 40;
/// Entries in an ordinal index block.
pub const ENTRIES: usize = CONTENT_SIZE / ENTRY;

const _: () = assert!(WIDTH_MAX <= CONTENT_SIZE && TARGET >= 2 + KEY_SIZE_MAX);

/// Rows as read: each its key and its values.
pub type Rows = Vec<(Vec<u8>, Vec<u8>)>;

/// Why a reader refused a part.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    /// The header holds a format version this reader does not know.
    Version(u16),
    /// A chunk does not match the checksum its index entry holds.
    Checksum,
    /// A field breaks a rule of the format; the text names the rule.
    Corrupt(&'static str),
    /// A chunk read failed, and so did the read of its whole block: the
    /// block needs repair from a peer by this reference.
    Repair(Reference),
}

/// The writer was given more rows than a part holds: they need more than
/// [`BLOCKS_MAX`] blocks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TooLarge;

/// How a table's columns are grouped (document 03, `layout`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Layout {
    /// One group of every column.
    Row,
    /// One group per column.
    Columnar,
    /// The groups given, by the table's column indexes from 0.
    Groups(Vec<Vec<u16>>),
}

/// The columns of a part and their groups. Column 0 is the hidden `_ts`,
/// a `u64`; the table's columns follow it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Schema {
    /// The schema version the part is written with.
    pub version: u64,
    /// Bytes of each column's values.
    pub widths: Vec<u16>,
    /// The groups, each its columns in the order stored.
    pub groups: Vec<Vec<u16>>,
}

impl Schema {
    /// The part schema of a table with columns of `widths` bytes and
    /// `layout`. `_ts` joins the one group of `row`, has a group of its own
    /// under `columnar`, and leads the first group under `groups(...)`.
    pub fn new(version: u64, widths: &[u16], layout: Layout) -> Schema {
        let columns = widths.len() as u16 + 1;
        let groups = match layout {
            Layout::Row => vec![(0..columns).collect()],
            Layout::Columnar => (0..columns).map(|c| vec![c]).collect(),
            Layout::Groups(groups) => {
                let mut groups: Vec<Vec<u16>> = groups
                    .iter()
                    .map(|g| g.iter().map(|&c| c + 1).collect())
                    .collect();
                groups.first_mut().expect("a group").insert(0, 0);
                groups
            }
        };
        let schema = Schema {
            version,
            widths: [&[8], widths].concat(),
            groups,
        };
        if let Err(rule) = schema.check() {
            panic!("invalid part schema: {rule}");
        }
        schema
    }

    /// Bytes of a row's values, `_ts` included.
    pub fn width(&self) -> usize {
        self.widths.iter().map(|&w| usize::from(w)).sum()
    }

    /// Bytes of a row of `group`'s columns.
    fn group_width(&self, group: &[u16]) -> usize {
        group
            .iter()
            .map(|&c| usize::from(self.widths[usize::from(c)]))
            .sum()
    }

    /// Where each column starts in a row's values.
    fn offsets(&self) -> Vec<usize> {
        let mut at = 0;
        self.widths
            .iter()
            .map(|&w| {
                at += usize::from(w);
                at - usize::from(w)
            })
            .collect()
    }

    fn check(&self) -> Result<(), &'static str> {
        let columns = self.widths.len();
        if !(1..=COLUMNS_MAX).contains(&columns) || self.widths[0] != 8 {
            return Err("columns: 1 to 1,025, the first `_ts` of 8 bytes");
        }
        if self.widths.contains(&0) || self.width() + 1 + columns > WIDTH_MAX {
            return Err("column widths: at least 1, and with 1 + the columns at most 65,536");
        }
        let mut seen = vec![false; columns];
        for group in &self.groups {
            if group.is_empty() {
                return Err("a group has a column");
            }
            for &c in group {
                match seen.get_mut(usize::from(c)) {
                    Some(seen @ false) => *seen = true,
                    _ => return Err("every column in exactly one group"),
                }
            }
        }
        if seen.contains(&false) {
            return Err("every column in exactly one group");
        }
        Ok(())
    }
}

/// An ordinal index entry: where one chunk is and what it holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    /// Ordinal of the chunk's first row in the part.
    pub first: u64,
    /// Rows in the chunk, at least 1.
    pub rows: u32,
    /// The data block holding the chunk.
    pub block: u32,
    /// Where the chunk starts in the block's content.
    pub offset: u32,
    /// Bytes of the chunk.
    pub length: u32,
    /// Checksum of the chunk's bytes.
    pub checksum: u128,
}

/// The content of a part's header block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Header {
    pub schema: Schema,
    /// The level the part was written for.
    pub level: u8,
    pub rows: u64,
    /// Smallest and largest `_ts`.
    pub ts_min: u64,
    pub ts_max: u64,
    /// First and last key.
    pub key_min: Vec<u8>,
    pub key_max: Vec<u8>,
    /// Per column, the bytes its encoded values take in the part's chunks,
    /// codec ids and parameters included.
    pub bytes: Vec<u64>,
    /// Key chunks, and each group's chunks.
    pub key_chunks: u32,
    pub chunks: Vec<u32>,
    pub data_blocks: u32,
    pub key_index_blocks: u32,
    pub ordinal_index_blocks: u32,
    /// The grid references of blocks 0 on, in order.
    pub blocks: Vec<Reference>,
}

/// A part as the writer made it: its header, whose `blocks` the caller
/// fills with the references the grid gives `blocks` once written, and
/// the contents of its blocks in order.
pub struct Part {
    pub header: Header,
    pub blocks: Vec<Vec<u8>>,
}

/// Packs chunks into data blocks in order, and makes their entries.
#[derive(Default)]
struct Packer {
    blocks: Vec<Vec<u8>>,
    entries: Vec<Entry>,
}

impl Packer {
    fn push(&mut self, first: usize, rows: usize, chunk: &[u8]) -> Result<(), TooLarge> {
        assert!(rows > 0 && !chunk.is_empty() && chunk.len() <= CONTENT_SIZE);
        if self
            .blocks
            .last()
            .is_none_or(|b| b.len() + chunk.len() > CONTENT_SIZE)
        {
            if self.blocks.len() == BLOCKS_MAX {
                return Err(TooLarge);
            }
            self.blocks.push(Vec::new());
        }
        let index = self.blocks.len() - 1;
        let block = &mut self.blocks[index];
        self.entries.push(Entry {
            first: first as u64,
            rows: rows as u32,
            block: index as u32,
            offset: block.len() as u32,
            length: chunk.len() as u32,
            checksum: checksum(chunk),
        });
        block.extend_from_slice(chunk);
        Ok(())
    }
}

/// Rows per chunk of a group of `columns` columns and `width` bytes a row:
/// so many that the chunk, plain and with its header, fits.
fn rows_per_chunk(columns: usize, width: usize) -> usize {
    if columns == 1 {
        CHUNK_ROWS_MAX.min((CONTENT_SIZE - 2) / width)
    } else {
        (TARGET / width).max(1)
    }
}

/// Writes `rows`, each a key and the values of every column of `schema` in
/// order, as a part for `level`. The keys must be strictly ascending.
pub fn write(schema: &Schema, level: u8, rows: &[(&[u8], &[u8])]) -> Result<Part, TooLarge> {
    assert!(!rows.is_empty() && level < LEVELS);
    schema.check().expect("a valid schema");
    let width = schema.width();
    for (key, values) in rows {
        assert!(key.len() <= KEY_SIZE_MAX && values.len() == width);
    }
    assert!(rows.windows(2).all(|w| w[0].0 < w[1].0), "keys ascend");
    let mut packer = Packer::default();

    let (mut start, mut firsts) = (0, Vec::new());
    while start < rows.len() {
        let (mut end, mut chunk) = (start, Vec::new());
        while end < rows.len() && (end == start || chunk.len() + 2 + rows[end].0.len() <= TARGET) {
            chunk.extend_from_slice(&(rows[end].0.len() as u16).to_le_bytes());
            chunk.extend_from_slice(rows[end].0);
            end += 1;
        }
        firsts.push(rows[start].0);
        packer.push(start, end - start, &chunk)?;
        start = end;
    }
    let key_chunks = packer.entries.len();

    let offsets = schema.offsets();
    let mut chunks = Vec::new();
    let mut bytes = vec![0u64; schema.widths.len()];
    for group in &schema.groups {
        let per = rows_per_chunk(group.len(), schema.group_width(group));
        let before = packer.entries.len();
        for (i, run) in rows.chunks(per).enumerate() {
            let mut chunk = vec![CHUNK_VERSION];
            for &c in group {
                let at = offsets[usize::from(c)];
                let w = usize::from(schema.widths[usize::from(c)]);
                let values: Vec<u8> = run
                    .iter()
                    .flat_map(|(_, v)| &v[at..at + w])
                    .copied()
                    .collect();
                let start = chunk.len();
                codec::encode(&values, w, &mut chunk);
                bytes[usize::from(c)] += (chunk.len() - start) as u64;
            }
            // The chunk bounds of document 01 section 4.
            assert!(if group.len() == 1 {
                run.len() <= CHUNK_ROWS_MAX
            } else {
                chunk.len() <= 2 * TARGET
            });
            packer.push(i * per, run.len(), &chunk)?;
        }
        chunks.push((packer.entries.len() - before) as u32);
    }
    let data_blocks = packer.blocks.len();

    let mut blocks = packer.blocks;
    let mut key_index: Vec<u8> = Vec::new();
    for first in &firsts {
        if key_index.is_empty() || key_index.len() + 2 + first.len() > CONTENT_SIZE {
            if !key_index.is_empty() {
                blocks.push(key_index);
            }
            key_index = 0u32.to_le_bytes().to_vec();
        }
        let count = u32::from_le_bytes(key_index[..4].try_into().expect("4 bytes")) + 1;
        key_index[..4].copy_from_slice(&count.to_le_bytes());
        key_index.extend_from_slice(&(first.len() as u16).to_le_bytes());
        key_index.extend_from_slice(first);
    }
    blocks.push(key_index);
    let key_index_blocks = blocks.len() - data_blocks;

    for entries in packer.entries.chunks(ENTRIES) {
        let mut block = Vec::with_capacity(CONTENT_SIZE);
        for e in entries {
            block.extend_from_slice(&e.first.to_le_bytes());
            block.extend_from_slice(&e.rows.to_le_bytes());
            block.extend_from_slice(&e.block.to_le_bytes());
            block.extend_from_slice(&e.offset.to_le_bytes());
            block.extend_from_slice(&e.length.to_le_bytes());
            block.extend_from_slice(&e.checksum.to_le_bytes());
        }
        blocks.push(block);
    }
    if blocks.len() > BLOCKS_MAX {
        return Err(TooLarge);
    }
    blocks.iter_mut().for_each(|b| b.resize(CONTENT_SIZE, 0));

    let ts = rows
        .iter()
        .map(|(_, v)| u64::from_le_bytes(v[..8].try_into().expect("8 bytes")));
    let header = Header {
        schema: schema.clone(),
        level,
        rows: rows.len() as u64,
        ts_min: ts.clone().min().expect("a row"),
        ts_max: ts.max().expect("a row"),
        key_min: rows[0].0.to_vec(),
        key_max: rows[rows.len() - 1].0.to_vec(),
        bytes,
        key_chunks: key_chunks as u32,
        chunks,
        data_blocks: data_blocks as u32,
        key_index_blocks: key_index_blocks as u32,
        ordinal_index_blocks: (blocks.len() - data_blocks - key_index_blocks) as u32,
        blocks: Vec::new(),
    };
    Ok(Part { header, blocks })
}

impl Header {
    /// Blocks of the part besides the header.
    fn block_count(&self) -> u64 {
        u64::from(self.data_blocks)
            + u64::from(self.key_index_blocks)
            + u64::from(self.ordinal_index_blocks)
    }

    /// Entries of the ordinal index: one per chunk.
    pub fn entries(&self) -> u64 {
        u64::from(self.key_chunks) + self.chunks.iter().map(|&c| u64::from(c)).sum::<u64>()
    }

    /// The header block's content.
    pub fn encode(&self) -> Vec<u8> {
        assert_eq!(self.blocks.len() as u64, self.block_count());
        let mut out = Vec::with_capacity(CONTENT_SIZE);
        let s = &self.schema;
        out.extend_from_slice(&VERSION.to_le_bytes());
        out.extend_from_slice(&[self.level, 0]);
        out.extend_from_slice(&(s.widths.len() as u16).to_le_bytes());
        out.extend_from_slice(&(s.groups.len() as u16).to_le_bytes());
        for field in [s.version, self.rows, self.ts_min, self.ts_max] {
            out.extend_from_slice(&field.to_le_bytes());
        }
        for field in [
            self.data_blocks,
            self.key_index_blocks,
            self.ordinal_index_blocks,
            self.key_chunks,
        ] {
            out.extend_from_slice(&field.to_le_bytes());
        }
        out.extend_from_slice(&(self.key_min.len() as u16).to_le_bytes());
        out.extend_from_slice(&(self.key_max.len() as u16).to_le_bytes());
        out.extend_from_slice(&[0; 4]);
        assert_eq!(out.len(), FIXED);
        out.extend_from_slice(&self.key_min);
        out.extend_from_slice(&self.key_max);
        for (width, bytes) in s.widths.iter().zip(&self.bytes) {
            out.extend_from_slice(&width.to_le_bytes());
            out.extend_from_slice(&bytes.to_le_bytes());
        }
        for (group, chunks) in s.groups.iter().zip(&self.chunks) {
            out.extend_from_slice(&(group.len() as u16).to_le_bytes());
            out.extend_from_slice(&chunks.to_le_bytes());
            group
                .iter()
                .for_each(|c| out.extend_from_slice(&c.to_le_bytes()));
        }
        for r in &self.blocks {
            out.extend_from_slice(&r.address.to_le_bytes());
            out.extend_from_slice(&r.checksum.to_le_bytes());
        }
        assert!(out.len() <= CONTENT_SIZE);
        out.resize(CONTENT_SIZE, 0);
        out
    }

    /// Reads a header block's content, checking every field that does not
    /// need the other blocks.
    pub fn decode(content: &[u8]) -> Result<Header, Error> {
        assert_eq!(content.len(), CONTENT_SIZE);
        let mut c = Cursor {
            bytes: content,
            at: 0,
        };
        let version = c.u16()?;
        if version != VERSION {
            return Err(Error::Version(version));
        }
        let (level, reserved, columns, groups) = (c.u8()?, c.u8()?, c.u16()?, c.u16()?);
        let (version, rows, ts_min, ts_max) = (c.u64()?, c.u64()?, c.u64()?, c.u64()?);
        let (data_blocks, key_index_blocks) = (c.u32()?, c.u32()?);
        let (ordinal_index_blocks, key_chunks) = (c.u32()?, c.u32()?);
        let (key_min, key_max) = (usize::from(c.u16()?), usize::from(c.u16()?));
        if reserved != 0 || c.take(4)? != [0; 4] {
            return Err(Error::Corrupt("reserved bytes are zero"));
        }
        if level >= LEVELS || rows == 0 || ts_min > ts_max || key_chunks == 0 {
            return Err(Error::Corrupt("level below 7, rows, key chunks, ts range"));
        }
        if key_min.max(key_max) > KEY_SIZE_MAX
            || usize::from(columns) > COLUMNS_MAX
            || groups > columns
        {
            return Err(Error::Corrupt("key, column and group bounds"));
        }
        let (key_min, key_max) = (c.take(key_min)?.to_vec(), c.take(key_max)?.to_vec());
        let (mut widths, mut bytes) = (Vec::new(), Vec::new());
        for _ in 0..columns {
            widths.push(c.u16()?);
            bytes.push(c.u64()?);
        }
        let (mut list, mut chunks) = (Vec::new(), Vec::new());
        for _ in 0..groups {
            let n = c.u16()?;
            chunks.push(c.u32()?);
            list.push((0..n).map(|_| c.u16()).collect::<Result<Vec<_>, _>>()?);
        }
        let schema = Schema {
            version,
            widths,
            groups: list,
        };
        if key_min > key_max {
            return Err(Error::Corrupt("the key range is ordered"));
        }
        schema.check().map_err(Error::Corrupt)?;
        let mut header = Header {
            schema,
            level,
            rows,
            ts_min,
            ts_max,
            key_min,
            key_max,
            bytes,
            key_chunks,
            chunks,
            data_blocks,
            key_index_blocks,
            ordinal_index_blocks,
            blocks: Vec::new(),
        };
        let blocks = header.block_count();
        if data_blocks == 0
            || key_index_blocks == 0
            || blocks > BLOCKS_MAX as u64
            || header.chunks.contains(&0)
            || u64::from(ordinal_index_blocks) != header.entries().div_ceil(ENTRIES as u64)
            // A group chunk decodes to at most a block's content, so a
            // reader never allocates more for the rows than that per chunk.
            || header.schema.groups.iter().zip(&header.chunks).any(|(g, &n)| {
                rows.saturating_mul(header.schema.group_width(g) as u64)
                    > u64::from(n) * CONTENT_SIZE as u64
            })
            // And the chunks are in the data blocks: a chunk of rows takes at
            // least its version and, per column, an id and one value's bytes.
            || header.schema.groups.iter().zip(&header.chunks).map(|(g, &n)| {
                u64::from(n) * (1 + g.len() + header.schema.group_width(g)) as u64
            }).sum::<u64>()
                > u64::from(data_blocks) * CONTENT_SIZE as u64
        {
            return Err(Error::Corrupt("block and chunk counts"));
        }
        for _ in 0..blocks {
            let (address, checksum) = (c.u64()?, c.u128()?);
            header.blocks.push(Reference { address, checksum });
        }
        if content[c.at..].iter().any(|&b| b != 0) {
            return Err(Error::Corrupt("zero after the references"));
        }
        Ok(header)
    }

    /// The ordinal index block holding entry `k`, and where in it.
    pub fn place(&self, k: u64) -> (usize, usize) {
        assert!(k < self.entries());
        let block = u64::from(self.data_blocks + self.key_index_blocks) + k / ENTRIES as u64;
        (block as usize, (k % ENTRIES as u64) as usize * ENTRY)
    }

    /// Entry `k` of the ordinal index, from the content of the block
    /// [`Header::place`] names.
    pub fn entry(&self, k: u64, block: &[u8]) -> Result<Entry, Error> {
        let mut c = Cursor {
            bytes: block,
            at: self.place(k).1,
        };
        let entry = Entry {
            first: c.u64()?,
            rows: c.u32()?,
            block: c.u32()?,
            offset: c.u32()?,
            length: c.u32()?,
            checksum: c.u128()?,
        };
        if entry.rows == 0
            || entry.length == 0
            || entry.block >= self.data_blocks
            || u64::from(entry.offset) + u64::from(entry.length) > CONTENT_SIZE as u64
        {
            return Err(Error::Corrupt("an entry names a chunk inside a data block"));
        }
        Ok(entry)
    }

    /// The bytes of the chunk `entry` names, from the content of its data
    /// block, checked against the entry's checksum.
    pub fn chunk<'a>(&self, entry: &Entry, block: &'a [u8]) -> Result<&'a [u8], Error> {
        let at = entry.offset as usize;
        let chunk = block
            .get(at..at + entry.length as usize)
            .ok_or(Error::Corrupt("a chunk inside its block"))?;
        if checksum(chunk) != entry.checksum {
            return Err(Error::Checksum);
        }
        Ok(chunk)
    }

    /// The encoded values of `column`, of `group`, in a chunk of `rows`
    /// rows, ready to read one or all. It reads the chunk's version and the
    /// codec ids and parameters of the columns before it, and skips their
    /// data and dictionaries by their sizes; [`Column::touched`] counts them.
    pub fn column<'a>(
        &self,
        group: usize,
        column: u16,
        rows: u32,
        chunk: &'a [u8],
    ) -> Result<Column<'a>, Error> {
        let s = &self.schema;
        let group = &s.groups[group];
        assert!(group.contains(&column), "a column of the group");
        if rows as usize * s.group_width(group) > CONTENT_SIZE {
            return Err(Error::Corrupt("a chunk decodes to at most a block"));
        }
        let mut at = version(chunk)?;
        let mut touched = at;
        for &c in group {
            let w = usize::from(s.widths[usize::from(c)]);
            let (col, len) = Column::parse(&chunk[at..], rows as usize, w)?;
            if c == column {
                col.count(touched);
                return Ok(col);
            }
            at += len;
            touched += col.touched();
        }
        unreachable!("a column of the group")
    }

    /// Every row of the part, each its key and its values, from the content
    /// of its blocks in order. `added` is appended to every row's values:
    /// the defaults of the columns the table gained after the part was
    /// written.
    // shortcut: every row in memory at once, which codecs let grow to
    // thousands of times the part's bytes; large parts want a streaming read.
    pub fn rows(&self, blocks: &[&[u8]], added: &[u8]) -> Result<Rows, Error> {
        assert_eq!(blocks.len() as u64, self.block_count());
        let s = &self.schema;
        let mut firsts = Vec::new();
        for block in &blocks[self.data_blocks as usize..][..self.key_index_blocks as usize] {
            let mut c = Cursor {
                bytes: block,
                at: 0,
            };
            let n = c.u32()?;
            if n == 0 || firsts.len() as u64 + u64::from(n) > u64::from(self.key_chunks) {
                return Err(Error::Corrupt("key index entries, one per key chunk"));
            }
            for _ in 0..n {
                let len = usize::from(c.u16()?);
                firsts.push(c.take(len)?);
            }
        }
        if firsts.len() != self.key_chunks as usize {
            return Err(Error::Corrupt("key index entries, one per key chunk"));
        }

        let entry = |k: u64| -> Result<(Entry, &[u8]), Error> {
            let entry = self.entry(k, blocks[self.place(k).0])?;
            Ok((entry, self.chunk(&entry, blocks[entry.block as usize])?))
        };
        let mut out: Rows = Vec::new();
        for k in 0..u64::from(self.key_chunks) {
            let (e, chunk) = entry(k)?;
            let mut c = Cursor {
                bytes: chunk,
                at: 0,
            };
            if e.first != out.len() as u64 {
                return Err(Error::Corrupt("chunks follow each other"));
            }
            for row in 0..e.rows {
                let len = usize::from(c.u16()?);
                let key = c.take(len)?;
                if len > KEY_SIZE_MAX
                    || (row == 0 && key != firsts[k as usize])
                    || out.last().is_some_and(|(last, _)| last[..] >= *key)
                {
                    return Err(Error::Corrupt("keys ascend and match the key index"));
                }
                out.push((key.to_vec(), Vec::new()));
            }
            if c.at != chunk.len() {
                return Err(Error::Corrupt("a key chunk holds its rows"));
            }
        }
        if out.len() as u64 != self.rows {
            return Err(Error::Corrupt("the part's rows"));
        }

        let width = s.width();
        out.iter_mut().for_each(|(_, v)| v.resize(width, 0));
        let offsets = s.offsets();
        let (mut bytes, mut values) = (vec![0u64; s.widths.len()], Vec::new());
        let mut k = u64::from(self.key_chunks);
        for (g, group) in s.groups.iter().enumerate() {
            let mut first = 0;
            for _ in 0..self.chunks[g] {
                let (e, chunk) = entry(k)?;
                k += 1;
                let rows = e.rows as usize;
                if e.first != first as u64
                    || first + rows > out.len()
                    || rows * s.group_width(group) > CONTENT_SIZE
                {
                    return Err(Error::Corrupt("a group's chunks hold its rows in order"));
                }
                let mut at = version(chunk)?;
                for &column in group {
                    let w = usize::from(s.widths[usize::from(column)]);
                    let (col, len) = Column::parse(&chunk[at..], rows, w)?;
                    at += len;
                    bytes[usize::from(column)] += len as u64;
                    values.clear();
                    col.decode(&mut values)?;
                    let to = offsets[usize::from(column)];
                    for (row, value) in out[first..first + rows].iter_mut().zip(values.chunks(w)) {
                        row.1[to..to + w].copy_from_slice(value);
                    }
                }
                if at != chunk.len() {
                    return Err(Error::Corrupt("a group chunk holds its columns"));
                }
                first += rows;
            }
            if first != out.len() {
                return Err(Error::Corrupt("a group's chunks hold its rows in order"));
            }
        }

        let ts = out
            .iter()
            .map(|(_, v)| u64::from_le_bytes(v[..8].try_into().expect("8 bytes")));
        if ts.clone().min() != Some(self.ts_min)
            || ts.max() != Some(self.ts_max)
            || out[0].0 != self.key_min
            || out[out.len() - 1].0 != self.key_max
            || bytes != self.bytes
        {
            return Err(Error::Corrupt("ranges and statistics match the rows"));
        }
        out.iter_mut().for_each(|(_, v)| v.extend_from_slice(added));
        Ok(out)
    }
}

/// Where a group chunk's columns start, once its version is checked.
fn version(chunk: &[u8]) -> Result<usize, Error> {
    if chunk.first() != Some(&CHUNK_VERSION) {
        return Err(Error::Corrupt("a group chunk of version 1"));
    }
    Ok(1)
}

/// Reads fields one after another, refusing to go past the end.
struct Cursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let bytes = self
            .bytes
            .get(self.at..self.at + n)
            .ok_or(Error::Corrupt("a field inside its block"))?;
        self.at += n;
        Ok(bytes)
    }
    fn u16(&mut self) -> Result<u16, Error> {
        Ok(u16::from_le_bytes(
            self.take(2)?.try_into().expect("2 bytes"),
        ))
    }
    fn u32(&mut self) -> Result<u32, Error> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().expect("4 bytes"),
        ))
    }
    fn u64(&mut self) -> Result<u64, Error> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().expect("8 bytes"),
        ))
    }
    fn u128(&mut self) -> Result<u128, Error> {
        Ok(u128::from_le_bytes(
            self.take(16)?.try_into().expect("16 bytes"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limits_are_the_ones_document_01_gives() {
        assert_eq!((BLOCKS_MAX, ENTRIES, CONTENT_SIZE), (4_644, 3_276, 131_040));
    }
}
