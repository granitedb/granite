//! Reading parts of format version 5 (document 01 section 4) a chunk at a
//! time, for scans and compactions. It does no I/O: a call asks for one
//! block to read, or loads one chunk from the blocks it holds, or finds
//! the data ready. Every buffer is sized when the reader is built, for the
//! tree's schema and parts of up to its `rows_max` rows, so no call
//! allocates after that.
//!
//! [`Parts`] holds a run of parts, the decoded headers of the last few, and
//! the last index block (key index or ordinal index) and data block read.
//! [`Seq`] reads one sequence of chunks of a part, its key chunks or one
//! group's chunks, at a row ordinal. [`Source`] is a scan's view of one
//! level: rows in key order, each part only within its manifest key range,
//! entered through its key index at the scan's first key.

use granite_columnar::codec::{Kind, Values};
use granite_columnar::part::{CONTENT_SIZE, Entry, Error, Header, KEY_SIZE_MAX, Schema};
use granite_columnar::writer::Work;
use granite_storage::grid::{BlockType, Reference};

use crate::manifest::Part;

/// What a call of a reader leads to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    /// The data asked for is ready.
    Ready,
    /// Read this block and hand its content to [`Parts::read`].
    Read(Reference, BlockType),
    /// A chunk was loaded; call again.
    Chunk,
}

/// A block a reader holds: block `at.1` of part `at.0`.
struct Kept {
    at: Option<(usize, u32)>,
    bytes: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Pending {
    Header(usize),
    Index(usize, u32),
    Data(usize, u32),
}

/// A run of parts: one source of a scan, or the inputs on one side of a
/// compaction.
pub(crate) struct Parts {
    pub(crate) parts: Vec<Part>,
    /// The tree's schema and most rows a part, which every part's header
    /// must keep to.
    schema: Schema,
    rows_max: u64,
    /// The decoded headers of the last parts opened, part `i` in slot
    /// `i % headers.len()`, and which part each slot holds.
    headers: Vec<Header>,
    slots: Vec<Option<usize>>,
    index: Kept,
    data: Kept,
    pending: Option<Pending>,
    /// Headers read since [`Parts::start`].
    pub(crate) opened: u64,
    /// Chunks loaded and key index blocks searched, and their bytes, since
    /// the reader was built: what a test bounds per step.
    pub(crate) work: Work,
}

impl Parts {
    /// Room for `parts` parts of `schema` of at most `rows_max` rows, the
    /// headers of `keep` of them at once.
    pub(crate) fn new(schema: &Schema, rows_max: u64, parts: usize, keep: usize) -> Parts {
        let blocks = schema.blocks_max(rows_max) as usize;
        let kept = || Kept {
            at: None,
            bytes: Vec::with_capacity(CONTENT_SIZE),
        };
        Parts {
            parts: Vec::with_capacity(parts),
            schema: schema.clone(),
            rows_max,
            headers: (0..keep)
                .map(|_| Header::with_capacity(schema, blocks))
                .collect(),
            slots: vec![None; keep],
            index: kept(),
            data: kept(),
            pending: None,
            opened: 0,
            work: Work::default(),
        }
    }

    pub(crate) fn start<'a>(&mut self, parts: impl IntoIterator<Item = &'a Part>) {
        self.parts.clear();
        self.parts.extend(parts.into_iter().cloned());
        self.slots.fill(None);
        (self.index.at, self.data.at, self.pending, self.opened) = (None, None, None, 0);
    }

    pub(crate) fn len(&self) -> usize {
        self.parts.len()
    }

    /// The header of part `i`, which [`Parts::open`] made ready.
    pub(crate) fn header(&self, i: usize) -> &Header {
        let slot = i % self.headers.len();
        assert_eq!(self.slots[slot], Some(i), "the part's header is read");
        &self.headers[slot]
    }

    /// Makes the header of part `i` ready.
    pub(crate) fn open(&mut self, i: usize) -> Next {
        if self.slots[i % self.headers.len()] == Some(i) {
            return Next::Ready;
        }
        self.pending = Some(Pending::Header(i));
        Next::Read(self.parts[i].header, BlockType::PartHeader)
    }

    /// Makes block `b` of part `i` ready in the index buffer or the data
    /// buffer.
    fn block(&mut self, i: usize, b: u32, data: bool) -> Next {
        let kept = if data { &self.data } else { &self.index };
        if kept.at == Some((i, b)) {
            return Next::Ready;
        }
        let reference = *self
            .header(i)
            .blocks
            .get(b as usize)
            .expect("a block of the part");
        self.pending = Some(if data {
            Pending::Data(i, b)
        } else {
            Pending::Index(i, b)
        });
        Next::Read(reference, BlockType::PartData)
    }

    /// The content of the block the last call asked to read, after its grid
    /// header, as the grid verified it. A header that breaks the format,
    /// such as a minimal part's of document 01 section 3 before T1.3.5, is
    /// refused.
    /// Returns the part whose header it was, if it was one.
    pub(crate) fn read(&mut self, content: &[u8]) -> Result<Option<usize>, Error> {
        match self.pending.take().expect("a read was asked for") {
            Pending::Header(i) => {
                let slot = i % self.headers.len();
                self.slots[slot] = None;
                self.headers[slot].decode_into(content)?;
                let size = self.parts[i].size;
                check(&self.headers[slot], size, &self.schema, self.rows_max)?;
                self.slots[slot] = Some(i);
                self.opened += 1;
                return Ok(Some(i));
            }
            Pending::Index(i, b) => fill(&mut self.index, (i, b), content),
            Pending::Data(i, b) => fill(&mut self.data, (i, b), content),
        }
        Ok(None)
    }

    /// The content of key index block `j` of part `i`, or the block to
    /// read first.
    pub(crate) fn key_index(&mut self, i: usize, j: u32) -> Result<&[u8], Next> {
        let b = self.header(i).data_blocks + j;
        match self.block(i, b, false) {
            Next::Ready => Ok(&self.index.bytes),
            next => Err(next),
        }
    }
}

/// Refuses a decoded `header` that breaks what its manifest entry and its
/// tree promise: a part of `size` bytes, of the tree's `schema`, of at
/// most `rows_max` rows in at most as many chunks as those rows take. A
/// clipped part's manifest range may hold fewer keys than its rows, or
/// reach past them: only the size must agree.
pub(crate) fn check(
    header: &Header,
    size: u64,
    schema: &Schema,
    rows_max: u64,
) -> Result<(), Error> {
    if header.blocks.len() as u64 + 1 != size / granite_storage::grid::BLOCK_SIZE as u64 {
        return Err(Error::Corrupt("a header of its manifest entry's size"));
    }
    if header.schema != *schema {
        return Err(Error::Corrupt("a part of its tree's schema"));
    }
    if header.rows > rows_max || header.entries() > schema.chunks_max(rows_max) {
        return Err(Error::Corrupt("a part within its tree's rows and chunks"));
    }
    Ok(())
}

fn fill(kept: &mut Kept, at: (usize, u32), content: &[u8]) {
    kept.bytes.clear();
    kept.bytes.extend_from_slice(content);
    kept.at = Some(at);
}

/// One sequence of chunks of a run of parts, its key chunks or one group's,
/// read at a row ordinal of a part.
pub(crate) struct Seq {
    /// 0 for the key chunks, `1 + g` for group `g`'s.
    seq: usize,
    /// The part and the row wanted.
    part: usize,
    ordinal: u64,
    /// The next entry to look at, and the chunk loaded: its part, entry and
    /// bytes, and where its columns start.
    k: u64,
    loaded: Option<(usize, Entry)>,
    bytes: Vec<u8>,
    starts: Vec<usize>,
    /// In a key chunk: the row and the byte where the walk to a key is.
    walk: (u64, usize),
    /// The row wanted is the first of entry `k`'s chunk, not yet known.
    entry_start: bool,
    /// The first row entry `k` must start at, when it was walked onto.
    follows: Option<u64>,
    /// In a key chunk: the last key given, and its part and row; each key
    /// of a part must be above the one before.
    last: Vec<u8>,
    last_at: Option<(usize, u64)>,
}

impl Seq {
    /// A reader of chunks of at most `max` bytes, of groups of at most
    /// `columns` columns.
    pub(crate) fn new(max: usize, columns: usize) -> Seq {
        Seq {
            seq: 0,
            part: 0,
            ordinal: 0,
            k: 0,
            loaded: None,
            bytes: Vec::with_capacity(max),
            starts: Vec::with_capacity(columns),
            walk: (0, 0),
            entry_start: false,
            follows: None,
            last: Vec::with_capacity(if columns == 0 { KEY_SIZE_MAX } else { 0 }),
            last_at: None,
        }
    }

    /// Forgets the chunk loaded: its part's index now names another part.
    pub(crate) fn reset(&mut self) {
        (self.loaded, self.last_at) = (None, None);
    }

    /// Reads sequence `seq` from now on, at row `ordinal` of part `part`,
    /// looking for its chunk from entry `k`, or from the sequence's first
    /// when `None`.
    pub(crate) fn seek(&mut self, seq: usize, part: usize, ordinal: u64, k: Option<u64>) {
        if self.seq != seq || self.part != part {
            self.loaded = None;
        }
        (self.seq, self.part, self.ordinal, self.entry_start) = (seq, part, ordinal, false);
        if let Some(k) = k {
            (self.k, self.follows) = (k, None);
        } else if self.loaded.is_none() {
            self.k = u64::MAX;
        }
    }

    /// Reads sequence `seq` from now on, from the first row of entry `k`'s
    /// chunk of part `part`.
    pub(crate) fn seek_entry(&mut self, seq: usize, part: usize, k: u64) {
        self.seek(seq, part, 0, Some(k));
        self.loaded = None;
        self.entry_start = true;
    }

    /// The part, row and entry it is at.
    pub(crate) fn at(&self) -> (usize, u64, u64) {
        (self.part, self.ordinal, self.k)
    }

    /// Whether it is past the last of `rows` rows of its part.
    pub(crate) fn exhausted(&self, rows: u64) -> bool {
        !self.entry_start && self.ordinal >= rows
    }

    /// Moves to the next row of the part.
    pub(crate) fn advance(&mut self) {
        self.ordinal += 1;
    }

    /// Whether the chunk of the row it is at is loaded.
    fn ready(&self) -> bool {
        !self.entry_start
            && self.loaded.is_some_and(|(p, e)| {
                p == self.part
                    && e.first <= self.ordinal
                    && self.ordinal < e.first + u64::from(e.rows)
            })
    }

    /// Makes the chunk of the row it is at ready: finds its entry in the
    /// ordinal index, walking forward from the entry it last looked at, and
    /// loads it, checked against the entry and the format's bounds.
    pub(crate) fn ensure(&mut self, parts: &mut Parts) -> Result<Next, Error> {
        if self.ready() {
            return Ok(Next::Ready);
        }
        let i = self.part;
        if let next @ Next::Read(..) = parts.open(i) {
            return Ok(next);
        }
        let (base, count) = parts.header(i).sequence(self.seq);
        if self.k == u64::MAX || self.k < base {
            self.k = base;
        }
        if self.entry_start {
            if self.k >= base + count {
                return Err(Error::Corrupt("an entry of the sequence"));
            }
            let (b, _) = parts.header(i).place(self.k);
            if let next @ Next::Read(..) = parts.block(i, b as u32, false) {
                return Ok(next);
            }
            self.ordinal = parts.header(i).entry(self.k, &parts.index.bytes)?.first;
            self.entry_start = false;
        }
        if self.ordinal >= parts.header(i).rows {
            return Err(Error::Corrupt("a row of the part"));
        }
        let entry = loop {
            if self.k >= base + count {
                return Err(Error::Corrupt("a sequence's chunks hold the part's rows"));
            }
            let (b, _) = parts.header(i).place(self.k);
            if let next @ Next::Read(..) = parts.block(i, b as u32, false) {
                return Ok(next);
            }
            let header = parts.header(i);
            let entry = header.entry(self.k, &parts.index.bytes)?;
            // A sequence's chunks start at row 0 and follow each other,
            // with no gap and no overlap.
            let follows = if self.k == base {
                Some(0)
            } else {
                self.follows
            };
            if entry.first > self.ordinal || follows.is_some_and(|f| entry.first != f) {
                return Err(Error::Corrupt("chunks follow each other"));
            }
            let end = entry.first + u64::from(entry.rows);
            if self.ordinal < end {
                break entry;
            }
            (self.k, self.follows) = (self.k + 1, Some(end));
        };
        if let next @ Next::Read(..) = parts.block(i, entry.block, true) {
            return Ok(next);
        }
        let header = parts.header(i);
        if entry.length as usize > header.sequence_max(self.seq) {
            return Err(Error::Corrupt("a chunk within the format's bound"));
        }
        let chunk = header.chunk(&entry, &parts.data.bytes)?;
        if self.seq > 0 {
            header.starts(self.seq - 1, entry.rows, chunk, &mut self.starts)?;
        }
        self.bytes.clear();
        self.bytes.extend_from_slice(chunk);
        parts.work.chunks += 1;
        parts.work.bytes += u64::from(entry.length);
        self.loaded = Some((i, entry));
        self.walk = (entry.first, 0);
        Ok(Next::Chunk)
    }

    /// The key of the row it is at, in a key chunk made ready.
    pub(crate) fn key(&mut self) -> Result<&[u8], Error> {
        assert!(self.seq == 0 && self.ready());
        let corrupt = Error::Corrupt("a key chunk holds its keys");
        let (row, mut at) = self.walk;
        let mut row = row;
        if row > self.ordinal {
            (row, at) = (self.loaded.expect("a chunk").1.first, 0);
        }
        let len = |at: usize| -> Result<usize, Error> {
            let b = self.bytes.get(at..at + 2).ok_or(corrupt)?;
            let len = usize::from(u16::from_le_bytes([b[0], b[1]]));
            if len > KEY_SIZE_MAX || at + 2 + len > self.bytes.len() {
                return Err(corrupt);
            }
            Ok(len)
        };
        while row < self.ordinal {
            (row, at) = (row + 1, at + 2 + len(at)?);
        }
        let n = len(at)?;
        self.walk = (row, at);
        let key = &self.bytes[at + 2..at + 2 + n];
        let here = (self.part, self.ordinal);
        if self.last_at != Some(here) {
            let after = self
                .last_at
                .is_some_and(|(p, r)| p == self.part && r < self.ordinal);
            if after && key <= &self.last[..] {
                return Err(Error::Corrupt("a part's keys ascend"));
            }
            self.last.clear();
            self.last.extend_from_slice(key);
            self.last_at = Some(here);
        }
        Ok(key)
    }

    /// The values of column `j` of the group, in a group chunk made ready,
    /// and the row it is at in them.
    pub(crate) fn values<'a>(
        &'a self,
        header: &Header,
        j: usize,
    ) -> Result<(Values<'a>, usize), Error> {
        let (_, entry) = self.loaded.expect("a chunk");
        assert!(self.seq > 0 && self.ready());
        let column = header.schema.groups[self.seq - 1][j];
        let ty = header.schema.column(column);
        let (values, _) = Values::parse(&self.bytes[self.starts[j]..], entry.rows as usize, ty)?;
        Ok((values, (self.ordinal - entry.first) as usize))
    }
}

/// The value at `row` of `values`, a column of type kind `kind`: a
/// fixed-width value goes into `out`, a String or Bytes value is its
/// contents in the chunk. `None` for a null.
pub(crate) fn value<'a>(
    values: &Values<'a>,
    row: usize,
    fixed: bool,
    out: &'a mut Vec<u8>,
) -> Result<Option<&'a [u8]>, Error> {
    if !fixed {
        return values.contents(row);
    }
    out.clear();
    Ok(values.get(row, out)?.then_some(&out[..]))
}

/// Whether a column of this kind holds fixed-width values.
pub(crate) fn fixed(kind: Kind) -> bool {
    matches!(kind, Kind::Fixed(_))
}

/// Bytes of a row before its key and value in a scan's copy of the
/// memtables: the key's length (`u16`) and the value's (`u32`).
pub(crate) const ROW: usize = 6;

/// The key and value of the row at `at` of `rows`, and its end.
pub(crate) fn row(rows: &[u8], at: usize) -> (&[u8], &[u8], usize) {
    let key = usize::from(u16::from_le_bytes([rows[at], rows[at + 1]]));
    let value = u32::from_le_bytes(rows[at + 2..at + ROW].try_into().expect("4")) as usize;
    let start = at + ROW;
    let end = start + key + value;
    (&rows[start..start + key], &rows[start + key..end], end)
}

/// Where a scan source is in a part.
#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    /// Looking for the last key chunk whose first key is at or below the
    /// target, in key index block `block`, whose first entry is key chunk
    /// `first`; `candidate` is the last such so far.
    Seek {
        block: u32,
        first: u32,
        candidate: u32,
    },
    /// Skipping the rows below the target.
    Skip,
    /// At a row of the part.
    Row,
}

/// One source of a scan: the memtables' rows the scan copied, or a run of
/// parts read in key order, each within its manifest key range, rows
/// assembled from the key chunks and every group's chunks.
pub(crate) struct Source {
    /// The memtables' rows, each [`ROW`] bytes, key and value, and the next
    /// and how many are left.
    buffer: Vec<u8>,
    at: usize,
    left: u32,
    parts: Parts,
    /// The part being read, where in it, and the target: the scan's first
    /// key and whether it is excluded.
    part: usize,
    state: State,
    target: Vec<u8>,
    open: bool,
    /// The part was entered through its key index at a chunk past its
    /// first, whose first key must then be at or below the target.
    indexed: bool,
    keys: Seq,
    groups: Vec<Seq>,
    /// The row at the source's place, assembled once its chunks are ready,
    /// and whether it is taken; the last row taken stays until the next
    /// call that moves on.
    key: Vec<u8>,
    row: Vec<u8>,
    assembled: bool,
    taken: bool,
    /// A fixed-width value read, and the String and Bytes values of the
    /// row for its heap.
    value: Vec<u8>,
    width: usize,
    offsets: Vec<usize>,
    /// For each column, its group and place in it.
    places: Vec<(usize, usize)>,
}

impl Source {
    /// A source of up to `parts` parts of `schema` of at most `rows_max`
    /// rows, or of `memtables` bytes of the memtables' rows.
    pub(crate) fn new(schema: &Schema, rows_max: u64, parts: usize, memtables: usize) -> Source {
        let width = schema.width();
        let bound: usize = schema.columns.iter().map(|t| t.bound() as usize).sum();
        let mut places = vec![(0, 0); schema.columns.len()];
        for (g, group) in schema.groups.iter().enumerate() {
            for (j, &c) in group.iter().enumerate() {
                places[usize::from(c)] = (g, j);
            }
        }
        let groups = (0..schema.groups.len())
            .map(|g| Seq::new(schema.chunk_max(g), schema.groups[g].len()))
            .collect();
        Source {
            buffer: Vec::with_capacity(memtables),
            at: 0,
            left: 0,
            parts: Parts::new(schema, rows_max, parts, 1),
            part: 0,
            state: State::Row,
            target: Vec::with_capacity(KEY_SIZE_MAX),
            open: false,
            indexed: false,
            keys: Seq::new(granite_columnar::part::TARGET, 0),
            groups,
            key: Vec::with_capacity(KEY_SIZE_MAX),
            row: Vec::with_capacity(bound),
            assembled: false,
            taken: false,
            value: Vec::with_capacity(bound),
            width,
            offsets: schema.offsets(),
            places,
        }
    }

    /// Reads `parts` from the first key at or above `low`, or above it if
    /// `open`.
    pub(crate) fn start<'a>(
        &mut self,
        parts: impl IntoIterator<Item = &'a Part>,
        low: &[u8],
        open: bool,
    ) {
        self.parts.start(parts);
        self.keys.reset();
        self.groups.iter_mut().for_each(Seq::reset);
        self.left = 0;
        self.target.clear();
        self.target.extend_from_slice(low);
        self.open = open;
        self.enter(0);
    }

    fn enter(&mut self, part: usize) {
        let seek = State::Seek {
            block: 0,
            first: 0,
            candidate: 0,
        };
        (self.part, self.state, self.assembled, self.taken) = (part, seek, false, false);
    }

    /// The memtables' rows, `count` of them, written in strict key order
    /// into [`Source::buffer`], are the source's only rows.
    pub(crate) fn preload(&mut self, count: u32) {
        self.parts.start([]);
        self.keys.reset();
        self.groups.iter_mut().for_each(Seq::reset);
        (self.at, self.left, self.taken) = (0, count, false);
    }

    pub(crate) fn buffer(&mut self) -> &mut Vec<u8> {
        &mut self.buffer
    }

    /// Headers read since the source started.
    pub(crate) fn opened(&self) -> u64 {
        self.parts.opened
    }

    /// The reader's work since it was built.
    pub(crate) fn work(&self) -> Work {
        self.parts.work
    }

    /// The next block to read, or a chunk loaded, or the source's next row
    /// ready, or every row read.
    pub(crate) fn next(&mut self) -> Result<Next, Error> {
        if self.taken {
            self.taken = false;
            if self.parts.len() == 0 {
                let (_, _, end) = row(&self.buffer, self.at);
                (self.at, self.left) = (end, self.left - 1);
            } else {
                self.keys.advance();
                self.groups.iter_mut().for_each(Seq::advance);
                self.assembled = false;
            }
        }
        if self.parts.len() == 0 || self.assembled {
            return Ok(Next::Ready);
        }
        while self.part < self.parts.len() {
            match self.place()? {
                Some(next) => return Ok(next),
                None => self.enter(self.part + 1),
            }
        }
        Ok(Next::Ready)
    }

    /// Moves within the part being read: `Some` with what it did, or `None`
    /// when the part has no row left in its range.
    fn place(&mut self) -> Result<Option<Next>, Error> {
        let i = self.part;
        if let next @ Next::Read(..) = self.parts.open(i) {
            return Ok(Some(next));
        }
        let entry = &self.parts.parts[i];
        // The first row: at or above the scan's first key and the part's.
        if let State::Seek {
            block,
            first,
            mut candidate,
        } = self.state
        {
            if entry.key_min[..] > self.target[..] {
                self.target.clear();
                self.target.extend_from_slice(&entry.key_min);
                self.open = false;
            }
            let blocks = self.parts.header(i).key_index_blocks;
            let index = match self.parts.key_index(i, block) {
                Ok(index) => index,
                Err(next) => return Ok(Some(next)),
            };
            let searched = index.len() as u64;
            let (count, last, beyond) = search(index, &self.target)?;
            if let Some(n) = last {
                candidate = first + n;
            }
            self.parts.work.chunks += 1;
            self.parts.work.bytes += searched;
            if !beyond && block + 1 < blocks {
                self.state = State::Seek {
                    block: block + 1,
                    first: first + count,
                    candidate,
                };
                return Ok(Some(Next::Chunk));
            }
            if candidate >= self.parts.header(i).key_chunks {
                return Err(CORRUPT);
            }
            self.keys.seek_entry(0, i, u64::from(candidate));
            (self.state, self.indexed) = (State::Skip, candidate > 0);
            // One block of work a step: the key chunk loads on the next.
            return Ok(Some(Next::Chunk));
        }
        let rows = self.parts.header(i).rows;
        loop {
            if self.keys.exhausted(rows) {
                return Ok(None);
            }
            match self.keys.ensure(&mut self.parts)? {
                Next::Ready => {}
                next => return Ok(Some(next)),
            }
            let (target, open) = (&self.target, self.open);
            let ordinal = self.keys.ordinal;
            let key = self.keys.key()?;
            if std::mem::take(&mut self.indexed) && key > &target[..] {
                return Err(Error::Corrupt("a key index names its chunks' first keys"));
            }
            if self.state == State::Skip && (key < &target[..] || (open && key == &target[..])) {
                self.keys.advance();
                continue;
            }
            if key > &self.parts.parts[i].key_max[..] {
                return Ok(None);
            }
            if self.state == State::Skip {
                self.state = State::Row;
                for (g, seq) in self.groups.iter_mut().enumerate() {
                    seq.seek(1 + g, i, ordinal, None);
                }
            }
            self.key.clear();
            self.key.extend_from_slice(key);
            break;
        }
        for seq in &mut self.groups {
            match seq.ensure(&mut self.parts)? {
                Next::Ready => {}
                next => return Ok(Some(next)),
            }
        }
        self.assemble()?;
        Ok(Some(Next::Ready))
    }

    /// Builds the row at the source's place from its groups' chunks: every
    /// column in order, then the heap, as [`Header::rows`] gives them.
    fn assemble(&mut self) -> Result<(), Error> {
        let header = self.parts.header(self.part);
        let s = &header.schema;
        self.row.clear();
        self.row.resize(self.width, 0);
        let mut heap = 0u32;
        for (c, ty) in s.columns.iter().enumerate() {
            let (g, j) = self.places[c];
            let (values, r) = self.groups[g].values(header, j)?;
            let at = self.offsets[c] + usize::from(ty.nullable);
            let cell = value(&values, r, fixed(ty.kind), &mut self.value)?;
            if let Some(v) = cell {
                if ty.nullable {
                    self.row[self.offsets[c]] = 1;
                }
                if fixed(ty.kind) {
                    self.row[at..at + v.len()].copy_from_slice(v);
                } else {
                    let len = v.len() as u32;
                    self.row[at..at + 4].copy_from_slice(&heap.to_le_bytes());
                    self.row[at + 4..at + 8].copy_from_slice(&len.to_le_bytes());
                    self.row.extend_from_slice(v);
                    heap += len;
                }
            }
        }
        self.assembled = true;
        Ok(())
    }

    /// The source's next row, if it is ready and not taken.
    pub(crate) fn peek(&self) -> Option<(&[u8], &[u8])> {
        if self.taken {
            return None;
        }
        if self.parts.len() == 0 {
            return (self.left > 0).then(|| {
                let (key, value, _) = row(&self.buffer, self.at);
                (key, value)
            });
        }
        self.assembled.then_some((&self.key[..], &self.row[..]))
    }

    /// Takes the row [`Source::peek`] gives; it stays readable with
    /// [`Source::taken`] until the next call of [`Source::next`].
    pub(crate) fn advance(&mut self) {
        assert!(self.peek().is_some(), "a row to take");
        self.taken = true;
    }

    /// The row taken last.
    pub(crate) fn taken(&self) -> (&[u8], &[u8]) {
        assert!(self.taken);
        if self.parts.len() == 0 {
            let (key, value, _) = row(&self.buffer, self.at);
            return (key, value);
        }
        (&self.key, &self.row)
    }

    /// Hands the block asked for to the parts.
    pub(crate) fn read(&mut self, content: &[u8]) -> Result<(), Error> {
        self.parts.read(content).map(|_| ())
    }
}

const CORRUPT: Error = Error::Corrupt("a key index block holds its entries");

/// Searches a key index block for `key`: its entry count, the last of its
/// entries whose first key is at or below `key`, and whether one's is above
/// it, which ends the search in this block. A scan and a lookup share it.
pub(crate) fn search(index: &[u8], key: &[u8]) -> Result<(u32, Option<u32>, bool), Error> {
    let count = u32::from_le_bytes(index.get(..4).ok_or(CORRUPT)?.try_into().expect("4"));
    if count == 0 {
        return Err(CORRUPT);
    }
    let (mut at, mut last) = (4, None);
    for n in 0..count {
        let len = index.get(at..at + 2).ok_or(CORRUPT)?;
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        if index.get(at + 2..at + 2 + len).ok_or(CORRUPT)? > key {
            return Ok((count, last, true));
        }
        (last, at) = (Some(n), at + 2 + len);
    }
    Ok((count, last, false))
}
