//! The part format (document 01 section 4, Part format), version 5: the
//! rows of a part in key order, their keys in key chunks and their columns
//! in column groups, each group cut into chunks of consecutive rows, and a
//! header block that describes the part and lists its blocks.
//!
//! A part's blocks, after the header, are numbered from 0 in this order:
//! the data blocks, which hold every chunk (the key chunks, then each
//! group's chunks in group order) packed in that order, a chunk never split;
//! the key index blocks, which hold the first key of each key chunk; the
//! ordinal index blocks, which hold one fixed-size entry per chunk in the
//! same order: its first row ordinal, its rows, and its block, offset,
//! length and checksum; and the filter blocks, which hold the lines of the
//! part's primary-key filter ([`crate::filter`]). Blocks refer to each
//! other by these numbers; only the header holds grid references, the
//! extent map from number to address. Each of these blocks is a part block
//! of the grid, whose header holds the part's id and the block's number
//! instead of its address, so the part moves to other addresses with only
//! its header rewritten (Relocatable parts). Every field is little-endian
//! and every unused byte is zero. A group's chunk is a header version byte, then each
//! column of the group in the group's order, its values for the chunk's
//! rows encoded by [`crate::codec`]: for a fixed-width column a codec id,
//! its parameters, its data; a nullable column's validity chunk before
//! that; a String or Bytes column's offsets and contents in its place.
//!
//! The reader works on block contents (after the grid header) as the grid
//! verified them, and still trusts nothing in them: every field it uses is
//! checked, and a part that breaks a rule is refused with an [`Error`].

use crate::codec::{self, Kind, Type, Values};
use crate::filter::{self, LINE, LINES_PER_BLOCK, LINES_START};
use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE, Reference};

/// Levels of a tree: level 0, whose parts may overlap, and 1 to 6
/// (document 01 section 3, Levels).
pub const LEVELS: u8 = 7;
/// Longest key a part may hold: the largest primary key between a 64-bit
/// token and a 64-bit timestamp (document 01 section 3, Keys).
// shortcut: secondary index keys (document 01 section 6) may be longer;
// raise this when their encoding is fixed.
pub const KEY_SIZE_MAX: usize = FORMAT.primary_key_size_max as usize + 16;
/// The part format version this code writes and reads.
pub const VERSION: u16 = 5;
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
/// Most bytes of a row at its largest, `_ts` and every String and Bytes
/// value at its maximum included, and of a group chunk's header for all its
/// columns (a version byte and the codec ids of each column), so that a
/// chunk of one row of a multi-column group stays within twice the target.
pub const WIDTH_MAX: usize = 2 * TARGET;
/// Bytes of the header before its keys.
const FIXED: usize = 64;
/// Bytes of a column in the header: kind, size and statistic.
const COLUMN: usize = 13;
/// Bytes of the largest header without its references: the fixed fields,
/// two longest keys, and every column in a group of its own.
const HEADER_MAX: usize = FIXED + 2 * KEY_SIZE_MAX + COLUMNS_MAX * (COLUMN + 6 + 2);
/// Most blocks of a part besides its header: as many references as the
/// largest header has room for.
pub const BLOCKS_MAX: usize = (CONTENT_SIZE - HEADER_MAX) / 24;
/// Bytes of an ordinal index entry.
const ENTRY: usize = 40;
/// Entries in an ordinal index block.
pub const ENTRIES: usize = CONTENT_SIZE / ENTRY;

const _: () = assert!(WIDTH_MAX <= CONTENT_SIZE && TARGET >= 2 + KEY_SIZE_MAX);
// Every table the schema admits fits a part: its row limit counts what a part
// adds, against the bound a part checks.
const _: () = assert!(FORMAT.row_size_max as usize <= WIDTH_MAX);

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

/// Why the writer refused rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// More rows than a part holds: they need more than [`BLOCKS_MAX`]
    /// blocks.
    TooLarge,
    /// A String or Bytes value is longer than its column's maximum.
    TooLong,
    /// A String value is not valid UTF-8.
    NotUtf8,
}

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
    /// What each column holds.
    pub columns: Vec<Type>,
    /// The groups, each its columns in the order stored.
    pub groups: Vec<Vec<u16>>,
}

impl Schema {
    /// The part schema of a table with `columns` and `layout`. `_ts` joins
    /// the one group of `row`, has a group of its own under `columnar`, and
    /// leads the first group under `groups(...)`.
    pub fn new(version: u64, columns: &[Type], layout: Layout) -> Schema {
        let types = [&[Type::fixed(8)], columns].concat();
        let columns = types.len() as u16;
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
            columns: types,
            groups,
        };
        if let Err(rule) = schema.check() {
            panic!("invalid part schema: {rule}");
        }
        schema
    }

    /// Bytes of a row's columns, `_ts` included, without its heap: each
    /// column's [`Type::width`].
    pub fn width(&self) -> usize {
        self.columns.iter().map(|t| t.width()).sum()
    }

    /// Bytes of a row of `group`'s columns, without the heap.
    fn group_width(&self, group: &[u16]) -> usize {
        group.iter().map(|&c| self.column(c).width()).sum()
    }

    fn column(&self, c: u16) -> Type {
        self.columns[usize::from(c)]
    }

    /// Where each column starts in a row's values.
    fn offsets(&self) -> Vec<usize> {
        let mut at = 0;
        self.columns
            .iter()
            .map(|t| {
                at += t.width();
                at - t.width()
            })
            .collect()
    }

    fn check(&self) -> Result<(), &'static str> {
        let columns = self.columns.len();
        if !(1..=COLUMNS_MAX).contains(&columns) || self.columns[0] != Type::fixed(8) {
            return Err("columns: 1 to 1,025, the first `_ts` of 8 bytes");
        }
        let bound: u64 = self.columns.iter().map(|t| t.bound()).sum();
        let ids: usize = self.columns.iter().map(|t| t.ids()).sum();
        if self.columns.iter().any(|t| t.kind == Kind::Fixed(0))
            || bound + 1 + ids as u64 > WIDTH_MAX as u64
        {
            return Err(
                "column widths: at least 1, and the largest row with 1 + the codec ids at most 65,536",
            );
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
    /// Filter blocks: as many as the filter's lines need.
    pub filter_blocks: u32,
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
    fn push(&mut self, first: usize, rows: usize, chunk: &[u8]) -> Result<(), Refused> {
        assert!(rows > 0 && !chunk.is_empty() && chunk.len() <= CONTENT_SIZE);
        if self
            .blocks
            .last()
            .is_none_or(|b| b.len() + chunk.len() > CONTENT_SIZE)
        {
            if self.blocks.len() == BLOCKS_MAX {
                return Err(Refused::TooLarge);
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

/// The value of the column of type `ty` at `at` in `row`, a row's values
/// as [`write()`] takes them, its columns `width` bytes: `None` for a null,
/// else a fixed-width value without its flag byte, or a String or Bytes
/// value's contents from the row's heap. The bytes of a null's slot are
/// not read.
fn cell(ty: Type, at: usize, width: usize, row: &[u8]) -> Option<&[u8]> {
    if ty.nullable {
        match row[at] {
            0 => return None,
            1 => {}
            _ => panic!("a flag byte is 0 or 1"),
        }
    }
    let value = &row[at + usize::from(ty.nullable)..at + ty.width()];
    if ty.max().is_none() {
        return Some(value);
    }
    let u32 = |b: &[u8]| u32::from_le_bytes(b.try_into().expect("4 bytes")) as usize;
    let (offset, len) = (u32(&value[..4]), u32(&value[4..]));
    let heap = &row[width..];
    let end = offset
        .checked_add(len)
        .filter(|&end| end <= heap.len())
        .expect("a slot inside the row's heap");
    Some(&heap[offset..end])
}

/// Writes `rows`, each a key and its values, as a part for `level`. The
/// keys must be strictly ascending. The values are the row encoding of
/// document 03 section 2.4 with `_ts` first: every column of `schema` in
/// order, a String or Bytes column a slot (offset and length, `u32` each)
/// into the heap that follows the columns, after a flag byte if nullable.
/// A String or Bytes value longer than its maximum, or a String value that
/// is not UTF-8, is refused, and nothing is written.
pub fn write<'r>(
    schema: &Schema,
    level: u8,
    rows: &[(&'r [u8], &'r [u8])],
) -> Result<Part, Refused> {
    assert!(!rows.is_empty() && level < LEVELS);
    schema.check().expect("a valid schema");
    let width = schema.width();
    let heap = schema.columns.iter().any(|t| t.max().is_some());
    for (key, values) in rows {
        assert!(key.len() <= KEY_SIZE_MAX && values.len() >= width);
        assert!(
            heap || values.len() == width,
            "no heap without String or Bytes"
        );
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
    let cell = |c: u16, row: &'r [u8]| -> Option<&'r [u8]> {
        let c = usize::from(c);
        cell(schema.columns[c], offsets[c], width, row)
    };
    let mut chunks = Vec::new();
    let mut bytes = vec![0u64; schema.columns.len()];
    let mut values = Vec::new();
    for group in &schema.groups {
        // A chunk takes at most its version, its codec ids and its rows'
        // bytes: each column's width and each String or Bytes value.
        let head = 1 + group.iter().map(|&c| schema.column(c).ids()).sum::<usize>();
        let size = |row: &'r [u8]| -> usize {
            let contents = group.iter().filter(|&&c| schema.column(c).max().is_some());
            schema.group_width(group)
                + contents
                    .map(|&c| cell(c, row).map_or(0, <[u8]>::len))
                    .sum::<usize>()
        };
        let before = packer.entries.len();
        let mut start = 0;
        while start < rows.len() {
            let (mut end, mut plain) = (start, 0);
            while end < rows.len() {
                let next = plain + size(rows[end].1);
                let fits = if group.len() == 1 {
                    end - start < CHUNK_ROWS_MAX && head + next <= CONTENT_SIZE
                } else {
                    next <= TARGET
                };
                if end > start && !fits {
                    break;
                }
                (end, plain) = (end + 1, next);
            }
            let run = &rows[start..end];
            let mut chunk = vec![CHUNK_VERSION];
            for &c in group {
                values.clear();
                values.extend(run.iter().map(|(_, v)| cell(c, v)));
                let at = chunk.len();
                codec::encode_values(schema.column(c), &values, &mut chunk)?;
                bytes[usize::from(c)] += (chunk.len() - at) as u64;
            }
            // The chunk bounds of document 01 section 4.
            assert!(chunk.len() <= head + plain);
            assert!(if group.len() == 1 {
                run.len() <= CHUNK_ROWS_MAX
            } else {
                chunk.len() <= 2 * TARGET
            });
            packer.push(start, run.len(), &chunk)?;
            start = end;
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
    let ordinal_index_blocks = blocks.len() - data_blocks - key_index_blocks;
    let lines = filter::build(
        rows.iter().map(|(key, _)| filter::hash(key)),
        filter::lines(rows.len() as u64),
    );
    for lines in lines.chunks(LINES_PER_BLOCK) {
        blocks.push([&[0; LINES_START], lines.as_flattened()].concat());
    }
    if blocks.len() > BLOCKS_MAX {
        return Err(Refused::TooLarge);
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
        ordinal_index_blocks: ordinal_index_blocks as u32,
        filter_blocks: (blocks.len() - data_blocks - key_index_blocks - ordinal_index_blocks)
            as u32,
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
            + u64::from(self.filter_blocks)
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
        out.extend_from_slice(&(s.columns.len() as u16).to_le_bytes());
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
        out.extend_from_slice(&self.filter_blocks.to_le_bytes());
        assert_eq!(out.len(), FIXED);
        out.extend_from_slice(&self.key_min);
        out.extend_from_slice(&self.key_max);
        for (ty, bytes) in s.columns.iter().zip(&self.bytes) {
            let (kind, size) = match ty.kind {
                Kind::Fixed(w) => (0, u32::from(w)),
                Kind::Bytes(max) => (1, max),
                Kind::String(max) => (2, max),
            };
            out.push(kind | u8::from(ty.nullable) << 7);
            out.extend_from_slice(&size.to_le_bytes());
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
        let filter_blocks = c.u32()?;
        if reserved != 0 {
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
        let (mut types, mut bytes) = (Vec::new(), Vec::new());
        for _ in 0..columns {
            let (byte, size) = (c.u8()?, c.u32()?);
            let kind = match byte & 0x7f {
                0 => Kind::Fixed(
                    u16::try_from(size).map_err(|_| Error::Corrupt("a column's width"))?,
                ),
                1 => Kind::Bytes(size),
                2 => Kind::String(size),
                _ => return Err(Error::Corrupt("a column of a known kind")),
            };
            types.push(Type {
                kind,
                nullable: byte & 0x80 != 0,
            });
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
            columns: types,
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
            filter_blocks,
            blocks: Vec::new(),
        };
        let blocks = header.block_count();
        if data_blocks == 0
            || key_index_blocks == 0
            || blocks > BLOCKS_MAX as u64
            || header.chunks.contains(&0)
            || u64::from(ordinal_index_blocks) != header.entries().div_ceil(ENTRIES as u64)
            || u64::from(filter_blocks) != filter::lines(rows).div_ceil(LINES_PER_BLOCK as u64)
            // A group chunk decodes to at most a block's content, so a
            // reader never allocates more for the rows than that per chunk.
            || header.schema.groups.iter().zip(&header.chunks).any(|(g, &n)| {
                rows.saturating_mul(header.schema.group_width(g) as u64)
                    > u64::from(n) * CONTENT_SIZE as u64
            })
            // And the chunks are in the data blocks: a chunk of rows takes at
            // least its version and the least of each column chunk.
            || header.schema.groups.iter().zip(&header.chunks).map(|(g, &n)| {
                let least: usize = g.iter().map(|&c| header.schema.column(c).least()).sum();
                u64::from(n) * (1 + least) as u64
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

    /// The filter block holding the line of a key's `hash` ([`filter::hash`]),
    /// and where the line starts in it: one cache line of the block, which
    /// [`filter::contains`] reads to tell whether the part may hold the key.
    pub fn filter(&self, hash: u128) -> (usize, usize) {
        let line = filter::line(hash, filter::lines(self.rows));
        let first = self.data_blocks + self.key_index_blocks + self.ordinal_index_blocks;
        let block = u64::from(first) + line / LINES_PER_BLOCK as u64;
        (
            block as usize,
            LINES_START + LINE * (line % LINES_PER_BLOCK as u64) as usize,
        )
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
    /// codec ids and parameters of the columns before it, and the last
    /// offset of each String or Bytes column before it, and skips their
    /// data, dictionaries and contents by their sizes; [`Values::touched`]
    /// counts them.
    pub fn column<'a>(
        &self,
        group: usize,
        column: u16,
        rows: u32,
        chunk: &'a [u8],
    ) -> Result<Values<'a>, Error> {
        let s = &self.schema;
        let group = &s.groups[group];
        assert!(group.contains(&column), "a column of the group");
        if rows as usize * s.group_width(group) > CONTENT_SIZE {
            return Err(Error::Corrupt("a chunk decodes to at most a block"));
        }
        let mut at = version(chunk)?;
        let mut touched = at;
        for &c in group {
            let (col, len) = Values::parse(&chunk[at..], rows as usize, s.column(c))?;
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
    /// of its blocks in order. The values are as [`write()`] takes them, with
    /// the heap in column order, each slot's offset the heap's length before
    /// its value, and a null's flag and slot zero. `added` goes after every
    /// row's columns, before its heap: the defaults of the columns the table
    /// gained after the part was written.
    // shortcut: every row in memory at once, which codecs let grow to
    // thousands of times the part's bytes; large parts want a streaming read.
    // shortcut: `added` holds fixed-width columns only; a String or Bytes
    // column added later needs its default's contents put in each heap, once
    // the tree reads this format.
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
        for (key, _) in &out {
            let hash = filter::hash(key);
            let (block, at) = self.filter(hash);
            let line = blocks[block]
                .get(at..at + LINE)
                .and_then(|l| l.try_into().ok());
            if !line.is_some_and(|l| filter::contains(l, hash)) {
                return Err(Error::Corrupt("the filter holds every key"));
            }
        }

        let width = s.width();
        out.iter_mut().for_each(|(_, v)| v.resize(width, 0));
        let offsets = s.offsets();
        let (mut bytes, mut value) = (vec![0u64; s.columns.len()], Vec::new());
        // Each String or Bytes column's values, row by row, for the heaps.
        let mut contents: Vec<Vec<Option<&[u8]>>> = vec![Vec::new(); s.columns.len()];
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
                    let (c, ty) = (usize::from(column), s.column(column));
                    let (col, len) = Values::parse(&chunk[at..], rows, ty)?;
                    at += len;
                    bytes[c] += len as u64;
                    for (r, row) in out[first..first + rows].iter_mut().enumerate() {
                        let cell = &mut row.1[offsets[c]..][..ty.width()];
                        let present = if ty.max().is_some() {
                            let v = col.contents(r)?;
                            contents[c].push(v);
                            v.is_some()
                        } else {
                            value.clear();
                            let present = col.get(r, &mut value)?;
                            if present {
                                cell[usize::from(ty.nullable)..].copy_from_slice(&value);
                            }
                            present
                        };
                        if ty.nullable {
                            cell[0] = u8::from(present);
                        }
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
        for (r, (_, v)) in out.iter_mut().enumerate() {
            v.extend_from_slice(added);
            let mut heap = 0u32;
            for (c, ty) in s.columns.iter().enumerate() {
                if let Some(Some(value)) = contents[c].get(r) {
                    // The schema bounds a row, so its heap fits a `u32`.
                    let len = value.len() as u32;
                    let slot = offsets[c] + usize::from(ty.nullable);
                    v[slot..slot + 4].copy_from_slice(&heap.to_le_bytes());
                    v[slot + 4..slot + 8].copy_from_slice(&len.to_le_bytes());
                    heap += len;
                    v.extend_from_slice(value);
                }
            }
        }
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
        assert_eq!((BLOCKS_MAX, ENTRIES, CONTENT_SIZE), (4_516, 3_276, 131_040));
    }
}
