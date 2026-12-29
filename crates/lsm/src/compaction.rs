//! One compaction (document 01 section 3, Compaction): a part of level N
//! merged with the parts of level N+1 that overlap it, written as new parts
//! of level N+1.
//!
//! It does no I/O. [`Compaction::step`] asks for one input block to read,
//! or loads or encodes one chunk, or hands out one output block to write.
//! The inputs are read through two sides, the part of level N and the parts
//! of level N+1; on equal keys the row of level N, the newer, wins. Output
//! parts are cut at `rows_max` rows, so a compaction of `k + 1` input parts
//! of at most `rows_max` rows each writes at most `k + 1` parts. Output
//! blocks come from a reservation taken when the compaction starts, lowest
//! first, so the addresses depend only on the inputs and not on when the
//! steps run.
//!
//! An output part is written as the part writer takes it: its keys, then
//! each group's values. The pass over the inputs' key chunks merges them and
//! records the order: for each input row, its side and whether it is kept,
//! and where a side moves on to its next part. Each group's pass then reads
//! that group's chunks of the inputs and follows the record, so no row is
//! held whole and nothing is merged twice.
//!
//! An input's rows outside its manifest key range, its visible range, are
//! dropped: a part installed clipped (document 01 section 4, Relocatable
//! parts) leaves only its visible rows in the outputs.

use granite_base::constants::FORMAT;
use granite_columnar::part::{CONTENT_SIZE, Error, Schema};
use granite_columnar::writer::{Pass, Work, Writer};
use granite_storage::free_set::{FreeSet, Reservation};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};

use crate::manifest::{LEVELS, Manifest, Part};
use crate::part;
use crate::reader::{Next, Parts, Seq, fixed, value};

const GROWTH: usize = FORMAT.lsm_growth_factor as usize;

/// Parts level `level` of a tree is kept at: a compaction takes a part out
/// of it whenever it holds more, at the start of the level's half of the
/// interval. Level 0 holds 1, each level below 8 times the one above.
pub const fn target(level: u8) -> usize {
    GROWTH.pow(level as u32)
}

/// Parts level `level` holds at most, at any instant: its target and the
/// part a flush or a compaction adds before the next compaction out of it
/// starts, and one more in level 0, where the checkpoint's flush lands in
/// the same interval as the beat's.
pub const fn parts_bound(level: u8) -> usize {
    target(level) + if level == 0 { 2 } else { 1 }
}

/// Input parts of a compaction out of `level` at most: the part, and the
/// parts of the level below it overlaps. Out of level 0 the part may
/// overlap every part of level 1. Out of a deeper level of `n > target`
/// parts into one of at most `8 * target + 1`, the part with the fewest
/// overlaps has at most `(n + 8 * target) / n < 9` of them: the overlapping
/// pairs of two levels of disjoint parts number at most the parts of both
/// minus one.
pub fn inputs_max(level: u8) -> usize {
    if level == 0 {
        1 + parts_bound(1)
    } else {
        1 + GROWTH
    }
}

/// Steps a compaction out of `level` takes at most, for parts of `schema`
/// of at most `rows_max` rows. Inputs and outputs are at most m =
/// [`inputs_max`] parts, each of at most C chunks
/// ([`Schema::chunks_max`]) and B blocks besides its header
/// ([`Schema::blocks_max`]), with G groups. A step reads one block, loads,
/// seals or ends one chunk, or writes one block:
///
/// - reads: a header per input, and for each chunk loaded at most an
///   ordinal index block and a data block;
/// - loads: each input chunk once in its sequence's pass, and at each
///   output part's group passes each side's chunk where the last pass
///   stopped again: at most m C + 2 m G;
/// - seals: at most C per output part, and G + 1 ends of a pass;
/// - writes: B + 1 per output part.
///
/// In all m (1 + 3 (C + 2 G) + C + G + 1 + B + 1) = m (3 + 4 C + 7 G + B).
pub fn steps_max(schema: &Schema, level: u8, rows_max: u64) -> u64 {
    let (c, b) = (schema.chunks_max(rows_max), schema.blocks_max(rows_max));
    let g = schema.groups.len() as u64;
    inputs_max(level) as u64 * (3 + 4 * c + 7 * g + b)
}

/// What a step asks of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Io {
    /// Read the block and hand its content to [`Compaction::read`].
    Read(Reference, BlockType),
    /// Write the block the step encoded, identity included, to this
    /// address and hand the reference to [`Compaction::written`].
    Write(u64, BlockType),
    /// The step loaded or encoded a chunk and asks for nothing.
    Chunk,
}

/// The part out of `level` of `tree` to compact next, if the level holds
/// more than its target: in level 0 the oldest, below it the part with the
/// fewest overlapping parts in the next level, the first in key order among
/// equals. A function of the manifest alone.
pub fn choose(manifest: &Manifest, tree: u32, level: u8) -> Option<&Part> {
    assert!(level + 1 < LEVELS);
    if manifest.level(tree, level).count() <= target(level) {
        return None;
    }
    if level == 0 {
        return manifest.level(tree, 0).next_back();
    }
    // shortcut: counts the overlaps of every part, O(n log n) at the beat;
    // a level of tens of thousands of parts takes more than a slice. Look
    // through a bounded window of the level when trees get that deep.
    manifest.level(tree, level).min_by_key(|p| {
        manifest
            .overlapping(tree, level + 1, &p.key_min, &p.key_max)
            .count()
    })
}

/// A row of the record: its side, the lower if set, ...
const LOWER: u8 = 1;
/// ... whether it is kept ...
const KEEP: u8 = 2;
/// ... or, instead of a row, the side moves to its next part.
const NEXT: u8 = 4;

/// The inputs on one side of a compaction: the part of level N, or the
/// parts of level N+1 that overlap it.
struct Side {
    parts: Parts,
    keys: Seq,
    group: Seq,
    /// Every part is read past its range.
    done: bool,
    /// Where each group's pass stopped: part, row and entry.
    stops: Vec<(usize, u64, u64)>,
}

impl Side {
    fn new(schema: &Schema, rows_max: u64, parts: usize) -> Side {
        let max = (0..schema.groups.len()).map(|g| schema.chunk_max(g)).max();
        let columns = schema.groups.iter().map(Vec::len).max();
        Side {
            parts: Parts::new(schema, rows_max, parts, parts),
            keys: Seq::new(granite_columnar::part::TARGET, 0),
            group: Seq::new(max.expect("a group"), columns.expect("a group")),
            done: false,
            stops: vec![(0, 0, 0); schema.groups.len()],
        }
    }

    fn start<'a>(&mut self, parts: impl IntoIterator<Item = &'a Part>) {
        self.parts.start(parts);
        self.keys.reset();
        self.group.reset();
        self.keys.seek(0, 0, 0, None);
        self.done = self.parts.len() == 0;
        self.stops.fill((0, 0, u64::MAX));
    }

    /// Makes the side's next key ready, recording the rows it drops and the
    /// parts it leaves: `Ok(Some(key))`, or `Ok(None)` when every part is
    /// read, or `Err` with the block to read or the chunk loaded.
    fn key(
        &mut self,
        side: u8,
        record: &mut Vec<u8>,
    ) -> Result<Result<Option<&[u8]>, Next>, Error> {
        loop {
            if self.done {
                return Ok(Ok(None));
            }
            let (i, _, _) = self.keys.at();
            if let next @ Next::Read(..) = self.parts.open(i) {
                return Ok(Err(next));
            }
            if !self.keys.exhausted(self.parts.header(i).rows) {
                match self.keys.ensure(&mut self.parts)? {
                    Next::Ready => {}
                    next => return Ok(Err(next)),
                }
                let entry = &self.parts.parts[i];
                let key = self.keys.key()?;
                if key < &entry.key_min[..] {
                    record.push(side);
                    self.keys.advance();
                    continue;
                }
                if key <= &entry.key_max[..] {
                    // Borrowed again for the caller.
                    return Ok(Ok(Some(self.keys.key()?)));
                }
            }
            // The rest of the part is outside its range, or there is none.
            record.push(side | NEXT);
            self.keys.seek(0, i + 1, 0, None);
            self.done = i + 1 == self.parts.len();
        }
    }
}

enum Pending {
    Read(usize),
    Write(u64, BlockType),
}

/// A compaction out of one level of a tree. Built once with its buffers
/// and started again for each compaction.
pub struct Compaction {
    pub(crate) tree: u32,
    rows_max: u64,
    /// The op the compaction started at, which names its output parts.
    op: u64,
    level: u8,
    active: bool,
    finished: bool,
    steps: u64,
    steps_max: u64,
    /// The part of `level`, then the parts of `level + 1` it overlaps.
    inputs: Vec<Part>,
    sides: [Side; 2],
    reservation: Option<Reservation>,
    writer: Writer,
    /// The order of the output part's rows, and how far a group's pass has
    /// followed it.
    record: Vec<u8>,
    followed: usize,
    /// A row's values of a group, and where each is: `None` for a null.
    cells: Vec<u8>,
    spans: Vec<Option<(usize, usize)>>,
    value: Vec<u8>,
    /// The outputs, with their key ranges in `keys` until the install
    /// copies them: each key after its `u16` length, the step allocating
    /// nothing.
    outputs: Vec<Part>,
    keys: Vec<u8>,
    pending: Option<Pending>,
}

impl Compaction {
    /// A compaction of tree `tree`, whose parts of `schema` hold at most
    /// `rows_max` rows.
    pub fn new(tree: u32, schema: &Schema, rows_max: u64) -> Compaction {
        let parts = inputs_max(0).max(inputs_max(1));
        let bound: usize = schema.columns.iter().map(|t| t.bound() as usize).sum();
        Compaction {
            tree,
            rows_max,
            op: 0,
            level: 0,
            active: false,
            finished: false,
            steps: 0,
            steps_max: 0,
            inputs: Vec::with_capacity(parts),
            sides: [
                Side::new(schema, rows_max, 1),
                Side::new(schema, rows_max, parts),
            ],
            reservation: None,
            writer: Writer::new(schema.clone(), rows_max),
            // Each input row, and each input part left.
            record: Vec::with_capacity(parts * (rows_max as usize + 1)),
            followed: 0,
            cells: Vec::with_capacity(bound),
            spans: Vec::with_capacity(schema.columns.len()),
            value: Vec::with_capacity(bound),
            outputs: Vec::with_capacity(parts),
            keys: Vec::with_capacity(parts * 2 * (2 + crate::manifest::KEY_SIZE_MAX)),
            pending: None,
        }
    }

    /// Whether a compaction is started and not yet installed.
    pub fn active(&self) -> bool {
        self.active
    }

    /// Starts compacting `part` of `level` with the parts of `level + 1`
    /// that overlap it in `manifest`, at `op`, reserving in `set` the most
    /// blocks the output can take, or returns `NoSpace` and starts nothing.
    pub fn start(
        &mut self,
        op: u64,
        manifest: &Manifest,
        part: &Part,
        set: &mut FreeSet,
    ) -> Result<(), granite_storage::growth::NoSpace> {
        assert!(!self.active, "the last compaction is installed");
        assert!(part.tree == self.tree && part.level + 1 < LEVELS);
        let level = part.level;
        self.inputs.clear();
        self.inputs.push(part.clone());
        self.inputs.extend(
            manifest
                .overlapping(self.tree, level + 1, &part.key_min, &part.key_max)
                .cloned(),
        );
        let count = self.inputs.len() as u64;
        assert!(
            self.inputs.len() <= inputs_max(level),
            "a compaction out of level {level} of tree {} takes {count} parts: the tree is full",
            self.tree
        );
        let blocks = self.writer.schema().blocks_max(self.rows_max) + 1;
        // A part of fewer blocks than a part of format 5 takes, such as a
        // minimal part of older trees, is refused when its header is read.
        for input in &self.inputs {
            assert!(
                input.size.is_multiple_of(BLOCK_SIZE as u64)
                    && (1..=blocks).contains(&(input.size / BLOCK_SIZE as u64)),
                "a part of at most {} rows",
                self.rows_max
            );
        }
        // No more output parts than inputs, each of at most `rows_max` rows.
        // Their keys and String and Bytes contents are stored raw, so the
        // inputs' data blocks hold them, all a part's blocks but its header
        // and its key index, ordinal index and filter blocks, at least one
        // of each; the rest of a row is the width.
        let schema = self.writer.schema();
        let data: u64 = self
            .inputs
            .iter()
            .map(|p| (p.size / BLOCK_SIZE as u64).saturating_sub(4))
            .sum();
        let rows = count * self.rows_max;
        let plain = data * CONTENT_SIZE as u64 + rows * schema.width() as u64;
        let reserved = schema.blocks_within(count, rows, plain).min(count * blocks);
        let reservation = manifest.reserve(set, reserved)?;
        let [upper, lower] = &mut self.sides;
        upper.start(&self.inputs[..1]);
        lower.start(&self.inputs[1..]);
        self.outputs.clear();
        self.keys.clear();
        self.record.clear();
        self.writer.start(level + 1);
        (self.level, self.active, self.finished, self.steps) = (level, true, false, 0);
        self.steps_max = steps_max(self.writer.schema(), level, self.rows_max);
        self.op = op;
        self.reservation = Some(reservation);
        Ok(())
    }

    /// The next step: the block to read, a chunk loaded or encoded, or the
    /// block encoded into `block`, a whole block whose header the grid
    /// seals, to write; `None` once every output block is written. A part
    /// that breaks the format stops the compaction with its error.
    pub fn step(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Result<Option<Io>, Error> {
        assert!(
            self.active && self.pending.is_none(),
            "the last step is done"
        );
        if self.finished {
            return Ok(None);
        }
        let io = self.next(set, block)?;
        match io {
            Some(_) => {
                self.steps += 1;
                assert!(
                    self.steps <= self.steps_max,
                    "a compaction within its steps"
                );
            }
            None => self.finished = true,
        }
        Ok(io)
    }

    fn next(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Result<Option<Io>, Error> {
        assert_eq!(block.len(), BLOCK_SIZE);
        let content = &mut block[HEADER_SIZE..];
        let kind = if let Some(index) = self.writer.block(content) {
            let ordinal = self.outputs.len() as u32;
            let id = part::id(self.tree, self.op, self.level + 1, ordinal);
            grid::identify(block, id, index);
            BlockType::PartData
        } else {
            match self.writer.pass() {
                Pass::Blocks => {
                    self.writer.header(content);
                    BlockType::PartHeader
                }
                Pass::Keys => return self.keys(),
                Pass::Group(g) => return self.gather(g),
            }
        };
        let reservation = self.reservation.as_mut().expect("a reservation");
        let address = set.acquire_reserved(reservation);
        self.pending = Some(Pending::Write(address, kind));
        Ok(Some(Io::Write(address, kind)))
    }

    /// A step of the pass over the keys: merges the sides' keys into the
    /// writer until a chunk is sealed or a block or a chunk is wanted.
    fn keys(&mut self) -> Result<Option<Io>, Error> {
        loop {
            let [upper, lower] = &mut self.sides;
            let a = match upper.key(0, &mut self.record)? {
                Ok(key) => key,
                Err(next) => return Ok(Some(io(&mut self.pending, 0, next))),
            };
            let b = match lower.key(LOWER, &mut self.record)? {
                Ok(key) => key,
                Err(next) => return Ok(Some(io(&mut self.pending, 1, next))),
            };
            let (side, key) = match (a, b) {
                (None, None) => break,
                (Some(a), None) => (0, a),
                (None, Some(b)) => (1, b),
                // The row of the upper level is newer.
                (Some(a), Some(b)) if a == b => {
                    self.record.push(LOWER);
                    lower.keys.advance();
                    continue;
                }
                (Some(a), Some(b)) if a < b => (0, a),
                (Some(_), Some(b)) => (1, b),
            };
            if self.writer.taken() == self.rows_max {
                break;
            }
            if !self.writer.key(key) {
                self.writer.seal().expect("a part within its bounds");
                return Ok(Some(Io::Chunk));
            }
            self.record.push(side | KEEP);
            if side == 0 {
                upper.keys.advance();
            } else {
                lower.keys.advance();
            }
        }
        if self.writer.taken() == 0 {
            // Every input row is merged: the compaction is written.
            return Ok(None);
        }
        self.writer.end().expect("a part within its bounds");
        self.followed = 0;
        for side in &mut self.sides {
            let (part, ordinal, k) = side.stops[0];
            side.group
                .seek(1, part, ordinal, (k != u64::MAX).then_some(k));
        }
        Ok(Some(Io::Chunk))
    }

    /// A step of group `g`'s pass: follows the record into the writer until
    /// a chunk is sealed or a block or a chunk is wanted.
    fn gather(&mut self, g: usize) -> Result<Option<Io>, Error> {
        while let Some(&r) = self.record.get(self.followed) {
            let s = usize::from(r & LOWER);
            let side = &mut self.sides[s];
            let (part, _, _) = side.group.at();
            if r & NEXT != 0 {
                side.group.seek(1 + g, part + 1, 0, None);
                self.followed += 1;
                continue;
            }
            match side.group.ensure(&mut side.parts)? {
                Next::Ready => {}
                next => return Ok(Some(io(&mut self.pending, s, next))),
            }
            if r & KEEP != 0 {
                let header = side.parts.header(part);
                self.cells.clear();
                self.spans.clear();
                for (j, &c) in header.schema.groups[g].iter().enumerate() {
                    let (values, row) = side.group.values(header, j)?;
                    let ty = header.schema.column(c);
                    let at = self.cells.len();
                    let cell = value(&values, row, fixed(ty.kind), &mut self.value)?;
                    self.spans.push(cell.map(|v| {
                        self.cells.extend_from_slice(v);
                        (at, self.cells.len())
                    }));
                }
                let cells = &self.cells;
                let row = self.spans.iter().map(|s| s.map(|(a, b)| &cells[a..b]));
                // An input's values are within the schema the writer checks.
                if !self
                    .writer
                    .row(row)
                    .map_err(|_| Error::Corrupt("a value of its column"))?
                {
                    self.writer.seal().expect("a part within its bounds");
                    return Ok(Some(Io::Chunk));
                }
            }
            self.sides[s].group.advance();
            self.followed += 1;
        }
        for side in &mut self.sides {
            side.stops[g] = side.group.at();
        }
        self.writer.end().expect("a part within its bounds");
        if let Pass::Group(next) = self.writer.pass() {
            self.followed = 0;
            for side in &mut self.sides {
                let (part, ordinal, k) = side.stops[next];
                side.group
                    .seek(1 + next, part, ordinal, (k != u64::MAX).then_some(k));
            }
        }
        Ok(Some(Io::Chunk))
    }

    /// The content of the block the last step asked to read, after its grid
    /// header, as the grid verified it. A header that breaks the format is
    /// refused, and so is one that names a block outside the grid or one
    /// `set` does not hold: the install releases every block a header
    /// names, the filter and key index blocks unread.
    pub fn read(&mut self, set: &FreeSet, content: &[u8]) -> Result<(), Error> {
        let Some(Pending::Read(s)) = self.pending.take() else {
            panic!("a read was asked for");
        };
        let parts = &mut self.sides[s].parts;
        if let Some(i) = parts.read(content)? {
            let grid = set.grid().blocks();
            let held = |a: u64| (1..=grid).contains(&a) && set.is_acquired(a);
            if !parts.header(i).blocks.iter().all(|r| held(r.address)) {
                return Err(Error::Corrupt("a part's blocks are its own"));
            }
        }
        Ok(())
    }

    /// The block the last step encoded was handed to the grid, which
    /// returned `reference`.
    pub fn written(&mut self, reference: Reference) {
        let Some(Pending::Write(address, kind)) = self.pending.take() else {
            panic!("a write was asked for");
        };
        assert_eq!(reference.address, address, "the block encoded");
        if kind == BlockType::PartData {
            self.writer.written(reference);
            return;
        }
        let part = self.writer.part();
        for key in [&part.key_min, &part.key_max] {
            self.keys
                .extend_from_slice(&(key.len() as u16).to_le_bytes());
            self.keys.extend_from_slice(key);
        }
        self.outputs.push(Part {
            tree: self.tree,
            level: self.level + 1,
            key_min: Vec::new(),
            key_max: Vec::new(),
            timestamp_min: part.ts_min,
            timestamp_max: part.ts_max,
            size: (part.blocks.len() as u64 + 1) * BLOCK_SIZE as u64,
            header: reference,
        });
        self.record.clear();
        self.writer.start(self.level + 1);
    }

    /// The work of its writer and its readers so far, for tests that bound
    /// a step.
    pub fn work(&self) -> Work {
        let mut work = self.writer.work();
        for side in &self.sides {
            let read = side.parts.work;
            (work.chunks, work.bytes) = (work.chunks + read.chunks, work.bytes + read.bytes);
        }
        work
    }

    /// Gives back the reservation of a compaction just started, which
    /// stops it.
    pub fn abandon(&mut self, set: &mut FreeSet) {
        assert!(self.active && self.steps == 0, "a compaction just started");
        set.forfeit(self.reservation.take().expect("a reservation"));
        self.active = false;
    }

    /// Replaces the inputs with the outputs in `manifest`, no more parts
    /// than the inputs, releases the inputs' blocks and gives back the rest of the
    /// reservation.
    pub fn install(&mut self, set: &mut FreeSet, manifest: &mut Manifest) {
        assert!(self.active && self.finished, "every block is written");
        let headers = self.sides.iter().flat_map(|side| {
            (0..side.parts.len()).map(|i| (side.parts.parts[i].header, side.parts.header(i)))
        });
        let named: u64 = headers
            .clone()
            .map(|(_, h)| 1 + h.blocks.len() as u64)
            .sum();
        let blocks: u64 = self.inputs.iter().map(|p| p.size / BLOCK_SIZE as u64).sum();
        assert_eq!(named, blocks, "every input block");
        assert!(
            self.outputs.len() <= self.inputs.len(),
            "no more parts out than in"
        );
        for part in &self.inputs {
            manifest.remove(part);
        }
        for (reference, header) in headers {
            set.release(reference.address);
            header.blocks.iter().for_each(|r| set.release(r.address));
        }
        let mut at = 0;
        for mut part in self.outputs.drain(..) {
            for key in [&mut part.key_min, &mut part.key_max] {
                let len = usize::from(u16::from_le_bytes([self.keys[at], self.keys[at + 1]]));
                key.extend_from_slice(&self.keys[at + 2..at + 2 + len]);
                at += 2 + len;
            }
            manifest.add(part).expect("room for the outputs");
        }
        set.forfeit(self.reservation.take().expect("a reservation"));
        self.active = false;
    }
}

/// The step's result for what side `s`'s reader asked.
fn io(pending: &mut Option<Pending>, s: usize, next: Next) -> Io {
    match next {
        Next::Read(reference, kind) => {
            *pending = Some(Pending::Read(s));
            Io::Read(reference, kind)
        }
        Next::Chunk => Io::Chunk,
        Next::Ready => unreachable!("a reader that wants something"),
    }
}
