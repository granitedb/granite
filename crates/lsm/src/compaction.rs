//! One compaction (document 01 section 3, Compaction): a part of level N
//! merged with the parts of level N+1 that overlap it, written as new parts
//! of level N+1.
//!
//! It does no I/O. [`Compaction::step`] asks for one input block to read or
//! hands out one output block to write, so a step copies at most one block
//! of rows. The input parts are read in key order through two sources, the
//! part of level N and the parts of level N+1; on equal keys the row of
//! level N, the newer, wins. Output parts are cut at `rows_max` rows, so a
//! compaction of `k + 1` input parts of at most `rows_max` rows each writes
//! at most `k + 1` parts. Output blocks come from a reservation taken when
//! the compaction starts, lowest first, so the addresses depend only on the
//! inputs and not on when the steps run.
//!
//! An input's rows outside its manifest key range, its visible range, are
//! dropped: a part installed clipped (document 01 section 4, Relocatable
//! parts) leaves only its visible rows in the outputs.

use granite_base::constants::FORMAT;
use granite_storage::free_set::{FreeSet, Reservation};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};

use crate::manifest::{LEVELS, Manifest, Part};
use crate::part::{self, CONTENT_SIZE, ROW, SPACE};
use crate::tree::LONGEST;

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

/// Steps a compaction out of `level` takes at most, for parts of at most
/// `rows_max` rows: each input block is read once and each output block
/// written once, and both inputs and outputs are at most
/// [`inputs_max`] parts of at most `rows_max` data blocks and a header.
pub fn steps_max(level: u8, rows_max: u64) -> u64 {
    2 * inputs_max(level) as u64 * (rows_max + 1)
}

/// What a step asks of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Io {
    /// Read the block and hand its content to [`Compaction::read`].
    Read(Reference, BlockType),
    /// Write the block the step encoded, identity included, to this
    /// address and hand the reference to [`Compaction::written`].
    Write(u64, BlockType),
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

/// The parts of one level read in key order, row by row, each only within
/// its manifest key range; a scan also keeps its copy of the memtables'
/// rows in one.
pub(crate) struct Source {
    /// The parts, and the part being read.
    parts: Vec<Part>,
    part: usize,
    /// Whether the header of the part being read is read.
    header: bool,
    /// Its data blocks, the next to read, and its rows not read yet.
    data: Vec<Reference>,
    block: usize,
    rows: u64,
    /// The data block being read, where its next row starts and how many
    /// rows are left in it.
    buffer: Vec<u8>,
    at: usize,
    left: u32,
}

impl Source {
    pub(crate) fn new(parts: usize, blocks: usize) -> Source {
        Source {
            parts: Vec::with_capacity(parts),
            part: 0,
            header: false,
            data: Vec::with_capacity(blocks),
            block: 0,
            rows: 0,
            buffer: Vec::with_capacity(CONTENT_SIZE),
            at: 0,
            left: 0,
        }
    }

    pub(crate) fn start<'a>(&mut self, parts: impl IntoIterator<Item = &'a Part>) {
        self.parts.clear();
        self.parts.extend(parts.into_iter().cloned());
        (self.part, self.header, self.left) = (0, false, 0);
    }

    /// The block to read before the next row, if any: `None` when a row is
    /// ready or every part is read.
    pub(crate) fn wants(&mut self) -> Option<(Reference, BlockType)> {
        if self.left > 0 {
            return None;
        }
        if self.header {
            if let Some(&data) = self.data.get(self.block) {
                return Some((data, BlockType::PartData));
            }
            assert_eq!(self.rows, 0, "a part holds the rows its header counts");
            (self.part, self.header) = (self.part + 1, false);
        }
        let part = self.parts.get(self.part)?;
        Some((part.header, BlockType::PartHeader))
    }

    /// Takes the block [`Source::wants`] named, noting its address and, for
    /// a header, those of its data blocks in `blocks`, if given.
    pub(crate) fn read(&mut self, content: &[u8], blocks: Option<&mut Vec<u64>>) {
        if !self.header {
            let (rows, data) = part::header(content);
            self.data.clear();
            self.data.extend(data);
            if let Some(blocks) = blocks {
                blocks.push(self.parts[self.part].header.address);
                blocks.extend(self.data.iter().map(|r| r.address));
            }
            (self.header, self.block, self.rows) = (true, 0, rows);
            return;
        }
        self.buffer.clear();
        self.buffer.extend_from_slice(content);
        (self.left, self.at) = part::count(&self.buffer);
        assert!(self.left > 0, "a data block holds a row");
        self.rows = self.rows.checked_sub(u64::from(self.left)).expect("rows");
        self.block += 1;
        self.clip();
    }

    /// Skips the rows of the part being read outside its manifest key
    /// range: those below it, and once a row is above it, the rest of the
    /// part, whose blocks are then not read. A part this shard wrote has its
    /// first and last key as its range, so only a clipped part loses rows.
    fn clip(&mut self) {
        let Some(part) = self.parts.get(self.part) else {
            return; // The memtables' rows.
        };
        while self.left > 0 {
            let (key, _, end) = part::row(&self.buffer, self.at);
            if key < &part.key_min[..] {
                (self.at, self.left) = (end, self.left - 1);
                continue;
            }
            if key > &part.key_max[..] {
                (self.left, self.block, self.rows) = (0, self.data.len(), 0);
            }
            return;
        }
    }

    /// Makes the `count` rows the caller wrote into [`Source::buffer`], in
    /// strict key order, the source's only rows.
    pub(crate) fn preload(&mut self, count: u32) {
        self.parts.clear();
        (self.part, self.header, self.at, self.left) = (0, false, 0, count);
    }

    pub(crate) fn buffer(&mut self) -> &mut Vec<u8> {
        &mut self.buffer
    }

    /// The row at `at` of the block being read.
    pub(crate) fn row(&self, at: usize) -> (&[u8], &[u8]) {
        let (key, value, _) = part::row(&self.buffer, at);
        (key, value)
    }

    /// Where the next row starts, if one is ready.
    pub(crate) fn at(&self) -> Option<usize> {
        (self.left > 0).then_some(self.at)
    }

    pub(crate) fn peek(&self) -> Option<(&[u8], &[u8])> {
        (self.left > 0).then(|| {
            let (key, value, _) = part::row(&self.buffer, self.at);
            (key, value)
        })
    }

    pub(crate) fn advance(&mut self) {
        let (key, _, end) = part::row(&self.buffer, self.at);
        if self.left > 1 {
            assert!(
                key < part::row(&self.buffer, end).0,
                "a part's rows are in key order"
            );
        }
        (self.at, self.left) = (end, self.left - 1);
        self.clip();
    }
}

enum Pending {
    Upper,
    Lower,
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
    /// The part of `level`, then the parts of `level + 1` it overlaps.
    inputs: Vec<Part>,
    upper: Source,
    lower: Source,
    reservation: Option<Reservation>,
    /// Every block of the inputs, released when the compaction is installed.
    blocks: Vec<u64>,
    /// The output data block being filled: where its next row goes, and its
    /// rows.
    out: Vec<u8>,
    at: usize,
    rows: u32,
    /// The output part being written: its rows, data blocks and keys.
    part_rows: u64,
    data: Vec<Reference>,
    key_min: Vec<u8>,
    key_max: Vec<u8>,
    timestamps: (u64, u64),
    outputs: Vec<Part>,
    pending: Option<Pending>,
}

impl Compaction {
    /// A compaction of tree `tree` whose parts hold at most `rows_max` rows.
    pub fn new(tree: u32, rows_max: u64) -> Compaction {
        let parts = inputs_max(0).max(inputs_max(1));
        let blocks = usize::try_from(rows_max).expect("rows");
        Compaction {
            tree,
            rows_max,
            op: 0,
            level: 0,
            active: false,
            finished: false,
            steps: 0,
            inputs: Vec::with_capacity(parts),
            upper: Source::new(1, blocks),
            lower: Source::new(parts, blocks),
            reservation: None,
            blocks: Vec::with_capacity(parts * (blocks + 1)),
            out: Vec::with_capacity(CONTENT_SIZE),
            at: 0,
            rows: 0,
            part_rows: 0,
            data: Vec::with_capacity(blocks),
            key_min: Vec::new(),
            key_max: Vec::new(),
            timestamps: (0, 0),
            outputs: Vec::with_capacity(parts),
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
        let mut data_blocks = 0;
        for input in &self.inputs {
            let blocks = input.size / BLOCK_SIZE as u64;
            assert!(
                input.size.is_multiple_of(BLOCK_SIZE as u64)
                    && (2..=self.rows_max + 1).contains(&blocks),
                "a part of at most {} rows",
                self.rows_max
            );
            data_blocks += blocks - 1;
        }
        // Each output part's data blocks but the last hold more than
        // SPACE - LONGEST bytes of rows, and the inputs hold at most SPACE
        // bytes of rows per data block; nor does an output part have more
        // data blocks than rows.
        let by_bytes = data_blocks * SPACE as u64 / (SPACE - LONGEST + 1) as u64 + 2 * count;
        let reservation = manifest.reserve(set, by_bytes.min(count * (self.rows_max + 1)))?;
        self.upper.start(&self.inputs[..1]);
        self.lower.start(&self.inputs[1..]);
        self.timestamps = self.inputs.iter().fold((u64::MAX, 0), |(min, max), p| {
            (min.min(p.timestamp_min), max.max(p.timestamp_max))
        });
        self.out.resize(CONTENT_SIZE, 0);
        self.blocks.clear();
        self.outputs.clear();
        self.data.clear();
        (self.at, self.rows, self.part_rows) = (part::ROWS, 0, 0);
        (self.level, self.active, self.finished, self.steps) = (level, true, false, 0);
        self.op = op;
        self.reservation = Some(reservation);
        Ok(())
    }

    /// The next step: the block to read or the block encoded into `block`,
    /// a whole block whose header the grid seals, to write; `None` once
    /// every output block is written.
    pub fn step(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Option<Io> {
        assert!(
            self.active && self.pending.is_none(),
            "the last step is done"
        );
        if self.finished {
            return None;
        }
        let io = self.next(set, block);
        match io {
            Some(_) => {
                self.steps += 1;
                assert!(
                    self.steps <= steps_max(self.level, self.rows_max),
                    "a compaction within its steps"
                );
            }
            None => self.finished = true,
        }
        io
    }

    fn next(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Option<Io> {
        loop {
            if let Some((reference, kind)) = self.upper.wants() {
                self.pending = Some(Pending::Upper);
                return Some(Io::Read(reference, kind));
            }
            if let Some((reference, kind)) = self.lower.wants() {
                self.pending = Some(Pending::Lower);
                return Some(Io::Read(reference, kind));
            }
            let upper = match (self.upper.peek(), self.lower.peek()) {
                (None, None) => return self.emit(set, block),
                (Some(_), None) => true,
                (None, Some(_)) => false,
                (Some((a, _)), Some((b, _))) if a == b => {
                    // The row of the upper level is newer.
                    self.lower.advance();
                    continue;
                }
                (Some((a, _)), Some((b, _))) => a < b,
            };
            let source = if upper { &self.upper } else { &self.lower };
            let (key, value) = source.peek().expect("a row");
            let end = self.at + ROW + key.len() + value.len();
            if self.part_rows == self.rows_max || end > CONTENT_SIZE {
                return self.emit(set, block);
            }
            let source = if upper {
                &mut self.upper
            } else {
                &mut self.lower
            };
            let (key, value) = source.peek().expect("a row");
            self.at = part::put(&mut self.out, self.at, key, value).expect("the row fits");
            if self.part_rows == 0 {
                self.key_min.clear();
                self.key_min.extend_from_slice(key);
            }
            self.key_max.clear();
            self.key_max.extend_from_slice(key);
            (self.rows, self.part_rows) = (self.rows + 1, self.part_rows + 1);
            source.advance();
        }
    }

    /// Hands out the output data block, or, once it is empty, the output
    /// part's header; `None` when there is neither. Output part `k` of the
    /// compaction at op `o` out of level `l` has the id of (tree, `o`,
    /// `l + 1`, `k`).
    fn emit(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Option<Io> {
        assert_eq!(block.len(), BLOCK_SIZE);
        let content = &mut block[HEADER_SIZE..];
        let kind = if self.rows > 0 {
            part::seal(&mut self.out, self.rows, self.at);
            content.copy_from_slice(&self.out);
            let ordinal = self.outputs.len() as u32;
            let id = part::id(self.tree, self.op, self.level + 1, ordinal);
            grid::identify(block, id, self.data.len() as u32);
            (self.at, self.rows) = (part::ROWS, 0);
            BlockType::PartData
        } else if !self.data.is_empty() {
            part::encode_header(self.part_rows, &self.data, content);
            BlockType::PartHeader
        } else {
            return None;
        };
        let reservation = self.reservation.as_mut().expect("a reservation");
        let address = set.acquire_reserved(reservation);
        self.pending = Some(Pending::Write(address, kind));
        Some(Io::Write(address, kind))
    }

    /// The content of the block the last step asked to read, after its grid
    /// header, as the grid verified it.
    pub fn read(&mut self, content: &[u8]) {
        match self.pending.take() {
            Some(Pending::Upper) => self.upper.read(content, Some(&mut self.blocks)),
            Some(Pending::Lower) => self.lower.read(content, Some(&mut self.blocks)),
            _ => panic!("a read was asked for"),
        }
    }

    /// The block the last step encoded was handed to the grid, which
    /// returned `reference`.
    pub fn written(&mut self, reference: Reference) {
        let Some(Pending::Write(address, kind)) = self.pending.take() else {
            panic!("a write was asked for");
        };
        assert_eq!(reference.address, address, "the block encoded");
        if kind == BlockType::PartData {
            self.data.push(reference);
            return;
        }
        self.outputs.push(Part {
            tree: self.tree,
            level: self.level + 1,
            key_min: self.key_min.clone(),
            key_max: self.key_max.clone(),
            timestamp_min: self.timestamps.0,
            timestamp_max: self.timestamps.1,
            size: (self.data.len() as u64 + 1) * BLOCK_SIZE as u64,
            header: reference,
        });
        self.data.clear();
        self.part_rows = 0;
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
        let blocks: u64 = self.inputs.iter().map(|p| p.size / BLOCK_SIZE as u64).sum();
        assert_eq!(
            self.blocks.len() as u64,
            blocks,
            "every input block is read or clipped"
        );
        assert!(
            self.outputs.len() <= self.inputs.len(),
            "no more parts out than in"
        );
        for part in &self.inputs {
            manifest.remove(part);
        }
        for &block in &self.blocks {
            set.release(block);
        }
        for part in self.outputs.drain(..) {
            manifest.add(part).expect("room for the outputs");
        }
        set.forfeit(self.reservation.take().expect("a reservation"));
        self.active = false;
    }
}
