//! A tree's memtables and their flush to level 0 (document 01 section 3,
//! Flush).
//!
//! Every `interval` ops, at the beat, [`Tree::beat`] finishes the flush the
//! previous beat started, adding its part to level 0 and dropping its
//! memtable, then freezes the mutable memtable and reserves in the free set
//! the most blocks its part can take. Writes go on into a fresh memtable
//! meanwhile. The flush itself runs in steps of one block each,
//! [`Tree::step`] and [`Tree::written`], which the caller interleaves with
//! other work as its slices allow; it must have run them all by the next
//! beat, or by the checkpoint, which finishes the flush first.
//!
//! The reservation is made at the beat and given back at the next, both
//! points fixed by the op number, and a reservation's blocks are taken
//! lowest first, so every replica writes the same blocks at the same
//! addresses however its steps fall between ops.
//!
//! Compaction (document 01 section 3, Compaction) is paced the same way.
//! The interval is split in two halves. At the start of a half,
//! [`Tree::compact`] starts a compaction out of every level of the half's
//! parity (0, 2, 4 in the first, 1, 3, 5 in the second) that holds more
//! than its target, so no level is read by one compaction and written by
//! another at once; the beat at the end of the half installs them. The
//! steps in between, [`Tree::compact_step`], [`Tree::compact_read`] and
//! [`Tree::compact_written`], are paced by op: the caller runs
//! [`Tree::quota`] steps after each op, which covers the worst case, so
//! every compaction ends within its half.

use granite_base::constants::FORMAT;
use granite_columnar::part::{BLOCKS_MAX, Schema};
use granite_columnar::writer::{Pass, Work, Writer};
use granite_storage::free_set::{FreeSet, Reservation};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};
use granite_storage::growth::NoSpace;

use crate::compaction::{self, Compaction, Io};
use crate::manifest::{self, KEY_SIZE_MAX, LEVELS, Manifest, Part};
use crate::memtable::{Full, Memtable, Memtables};
use crate::part;

/// Bytes of `_ts`, which a tree puts before each row's values.
pub const TS: usize = 8;

/// Why a beat did not happen; it changed nothing that a retry repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The free set lacks the blocks for the flush.
    NoSpace,
    /// The manifest has no room for the part.
    ManifestFull,
}

/// The timestamps of a memtable's inserts.
#[derive(Clone, Copy, Default)]
struct Rows {
    timestamp_min: u64,
    timestamp_max: u64,
}

/// A flush in progress: the frozen memtable read once for its keys and
/// once per group into the part writer, a chunk a step.
struct Flush {
    rows: Rows,
    /// The part's id, from the tree and the op of the beat.
    id: u64,
    reservation: Reservation,
    /// The next row of the pass, `0` at its end.
    next: usize,
    /// The block handed out and not yet written.
    encoded: Option<(u64, BlockType)>,
    header: Option<Reference>,
}

/// One LSM tree: its memtables and the flush of the frozen one.
pub struct Tree {
    pub(crate) id: u32,
    pub(crate) schema: Schema,
    interval: u64,
    memtables: Memtables,
    mutable: Rows,
    /// The oldest timestamp an insert may have: the newest inserted, and
    /// past the newest of the frozen memtable, so level 0 orders parts by
    /// their newest rows.
    floor: u64,
    flush: Option<Flush>,
    writer: Writer,
    /// An insert's row, `_ts` and the values.
    row: Vec<u8>,
    /// Rows a part holds at most, the memtable's too.
    pub(crate) rows_max: u64,
    /// The compactions of a half interval, one per level of its parity, and
    /// the one whose step waits for its block.
    compactions: Vec<Compaction>,
    pending: Option<usize>,
}

/// The most rows a tree of `schema` may hold in a part: the most whose
/// part fits its header's references ([`Schema::blocks_max`]), so that
/// writing a part is never refused.
pub fn rows_limit(schema: &Schema) -> u64 {
    let (mut low, mut high) = (1u64, 1 << 32);
    assert!(schema.blocks_max(low) <= BLOCKS_MAX as u64);
    while low < high {
        let mid = low + (high - low).div_ceil(2);
        if schema.blocks_max(mid) <= BLOCKS_MAX as u64 {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    low
}

impl Tree {
    /// Tree `id` of rows of `schema`, with two memtables of `capacity`
    /// bytes and at most `rows_max` rows, flushed every `interval` ops, an
    /// even number, into parts of at most `rows_max` rows, at most
    /// [`rows_limit`].
    pub fn new(id: u32, schema: Schema, capacity: u32, interval: u64, rows_max: u64) -> Tree {
        assert!(interval > 0 && interval.is_multiple_of(2));
        assert!(
            (1..=rows_limit(&schema)).contains(&rows_max),
            "a part of {rows_max} rows fits its header"
        );
        Tree {
            id,
            interval,
            memtables: Memtables::new(capacity),
            mutable: Rows::default(),
            floor: 0,
            flush: None,
            writer: Writer::new(schema.clone(), rows_max),
            row: Vec::with_capacity(TS + FORMAT.row_size_max as usize),
            rows_max,
            compactions: (0..LEVELS / 2)
                .map(|_| Compaction::new(id, &schema, rows_max))
                .collect(),
            pending: None,
            schema,
        }
    }

    /// The schema of the tree's rows, `_ts` first.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// Compaction steps the caller runs after each op: the most steps the
    /// compactions of a half interval take, spread over its ops.
    pub fn quota(&self) -> u64 {
        let half = |parity: u8| -> u64 {
            (parity..LEVELS - 1)
                .step_by(2)
                .map(|level| compaction::steps_max(&self.schema, level, self.rows_max))
                .sum()
        };
        half(0).max(half(1)).div_ceil(self.interval / 2)
    }

    /// Inserts `key` with `value`, the row of the table's columns as
    /// [`Schema::table_row`] writes it, written at `timestamp`, no older
    /// than any before, into the mutable memtable, with `timestamp` as its
    /// `_ts`; or returns [`Full`] and changes nothing: when its arena has no
    /// room, or when it holds `rows_max` rows and `key` is new.
    pub fn insert(&mut self, key: &[u8], value: &[u8], timestamp: u64) -> Result<(), Full> {
        assert!(key.len() <= KEY_SIZE_MAX, "a key of {} bytes", key.len());
        assert!(value.len() <= FORMAT.row_size_max as usize);
        assert!(
            timestamp >= self.floor,
            "timestamps grow, past a frozen memtable's"
        );
        self.row.clear();
        self.row.extend_from_slice(&timestamp.to_le_bytes());
        self.row.extend_from_slice(value);
        assert!(
            self.schema.canonical(&self.row),
            "a row of the tree's schema"
        );
        let mutable = self.memtables.mutable();
        let first = mutable.is_empty();
        if u64::from(mutable.len()) == self.rows_max && mutable.get(key).is_none() {
            return Err(Full);
        }
        self.memtables.insert(key, &self.row)?;
        self.floor = timestamp;
        if first {
            self.mutable.timestamp_min = timestamp;
        }
        self.mutable.timestamp_max = timestamp;
        Ok(())
    }

    /// The newest value of `key` in the memtables, which hold every row not
    /// yet in a part of the manifest, without its `_ts`.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.memtables.get(key).map(|row| &row[TS..])
    }

    /// The memtable that takes writes, then the one being flushed, if any.
    pub fn memtables(&self) -> (&Memtable, Option<&Memtable>) {
        (self.memtables.mutable(), self.memtables.frozen())
    }

    /// The memtables that hold rows, newest first, each with the oldest
    /// and the newest timestamp of its inserts: the mutable one, then the
    /// one being flushed.
    pub(crate) fn memtables_written(&self) -> impl Iterator<Item = (&Memtable, u64, u64)> {
        let mutable = self.memtables.mutable();
        let mutable = (!mutable.is_empty()).then_some((
            mutable,
            self.mutable.timestamp_min,
            self.mutable.timestamp_max,
        ));
        let frozen = self.memtables.frozen().map(|memtable| {
            let rows = &self.flush.as_ref().expect("a flush").rows;
            (memtable, rows.timestamp_min, rows.timestamp_max)
        });
        mutable.into_iter().chain(frozen)
    }

    /// Whether a frozen memtable waits for its flush to finish.
    pub fn flushing(&self) -> bool {
        self.flush.is_some()
    }

    /// Whether the tree has nothing in flight: no row in its memtables, no
    /// flush, no compaction started, and no level over its target, so no
    /// compaction would start at the next half either. A time bucket's tree
    /// is released then (`crate::segment`).
    pub fn idle(&self, manifest: &Manifest) -> bool {
        self.memtables.mutable().is_empty()
            && self.flush.is_none()
            && !self.compacting()
            && (0..LEVELS - 1)
                .all(|level| manifest.level(self.id, level).count() <= compaction::target(level))
    }

    /// Gives this tree, which must have nothing in flight, the id `id`, so
    /// that it takes the writes of that tree: a time bucket's, which
    /// reuses the memtables and buffers of a released one.
    pub(crate) fn rename(&mut self, id: u32) {
        assert!(
            self.memtables.mutable().is_empty() && self.flush.is_none() && !self.compacting(),
            "a tree in flight keeps its id"
        );
        self.id = id;
        for compaction in &mut self.compactions {
            compaction.tree = id;
        }
    }

    /// The beat at `op`, after its writes, of a tree alone in its free
    /// set: [`Tree::beat_install`], then [`Tree::beat_reserve`]. Call
    /// [`Tree::compact`] after it.
    pub fn beat(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &mut Manifest,
    ) -> Result<(), Refused> {
        self.beat_install(op, set, manifest)?;
        self.beat_reserve(op, set, manifest)
    }

    /// The first part of the beat at `op`, after its writes: at the end of
    /// each half interval, installs the half's compactions, whose steps
    /// must all have run and whose writes must have completed; on every
    /// `interval`-th op, then finishes the last flush, whose steps must all
    /// have run too. Each gives back its reservation. Trees that share a
    /// free set all run this part before any runs [`Tree::beat_reserve`]:
    /// the set's reservation cursor goes back to its first block only once
    /// no reservation is left, so a tree that reserved while another still
    /// held its own would move the cursor on by every reservation of the
    /// trees until the checkpoint, and reach the grid's end with blocks
    /// free before it (document 01 section 3, Flush).
    pub fn beat_install(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &mut Manifest,
    ) -> Result<(), Refused> {
        if !op.is_multiple_of(self.interval / 2) {
            return Ok(());
        }
        // An install adds no more parts than it removes.
        for compaction in self.compactions.iter_mut().filter(|c| c.active()) {
            compaction.install(set, manifest);
        }
        if !op.is_multiple_of(self.interval) {
            return Ok(());
        }
        self.finish(set, manifest)
            .map_err(|manifest::Full| Refused::ManifestFull)
    }

    /// The second part of the beat at `op`: on every `interval`-th op,
    /// starts the next flush, reserving its blocks, unless the mutable
    /// memtable is empty.
    pub fn beat_reserve(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &Manifest,
    ) -> Result<(), Refused> {
        if !op.is_multiple_of(self.interval) {
            return Ok(());
        }
        self.freeze(op, set, manifest)
            .map_err(|NoSpace| Refused::NoSpace)
    }

    /// At the start of each half interval, after the beat at `op` and, at a
    /// checkpoint, after the checkpoint is durable: starts a compaction out
    /// of every level of the half's parity that holds more parts than its
    /// target, in level order, each reserving its blocks. Returns
    /// [`NoSpace`] when `set` lacks them; the compactions this call started
    /// are then given back, and every replica does the same.
    pub fn compact(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &Manifest,
    ) -> Result<(), NoSpace> {
        if !op.is_multiple_of(self.interval / 2) {
            return Ok(());
        }
        assert!(
            self.compactions.iter().all(|c| !c.active()),
            "the last half's compactions are installed"
        );
        let parity = u8::from(!op.is_multiple_of(self.interval));
        for level in (parity..LEVELS - 1).step_by(2) {
            let Some(part) = compaction::choose(manifest, self.id, level) else {
                continue;
            };
            let started = self.compactions[usize::from(level / 2)].start(op, manifest, part, set);
            if started.is_err() {
                for compaction in self.compactions.iter_mut().filter(|c| c.active()) {
                    compaction.abandon(set);
                }
                return started;
            }
        }
        Ok(())
    }

    /// Whether a compaction is started and not installed yet.
    pub fn compacting(&self) -> bool {
        self.compactions.iter().any(Compaction::active)
    }

    /// The next step of the compactions: the block to read, or the block
    /// encoded into `block`, a whole block whose header the grid seals, to
    /// write;
    /// `None` once every compaction's blocks are written. Hand the block
    /// read to [`Tree::compact_read`], or the grid's reference to
    /// [`Tree::compact_written`], before the next step. After an error the
    /// compaction cannot go on and the next beat cannot install it: the
    /// shard stops the replica, as after a failed write.
    pub fn compact_step(
        &mut self,
        set: &mut FreeSet,
        block: &mut [u8],
    ) -> Result<Option<Io>, granite_columnar::part::Error> {
        assert!(self.pending.is_none(), "the last step is done");
        for (i, compaction) in self.compactions.iter_mut().enumerate() {
            if !compaction.active() {
                continue;
            }
            match compaction.step(set, block)? {
                Some(Io::Chunk) => return Ok(Some(Io::Chunk)),
                Some(io) => {
                    self.pending = Some(i);
                    return Ok(Some(io));
                }
                None => {}
            }
        }
        Ok(None)
    }

    /// The content of the block the last step asked to read, after its grid
    /// header, as the grid verified it, and `set`. A part that breaks the
    /// format is refused with its error, and the compaction cannot go on:
    /// the shard stops the replica, as after a failed write, since the next
    /// beat cannot install the compaction.
    pub fn compact_read(
        &mut self,
        set: &FreeSet,
        content: &[u8],
    ) -> Result<(), granite_columnar::part::Error> {
        let i = self.pending.take().expect("a step");
        self.compactions[i].read(set, content)
    }

    /// The block the last step encoded was handed to the grid, which
    /// returned `reference`.
    pub fn compact_written(&mut self, reference: Reference) {
        let i = self.pending.take().expect("a step");
        self.compactions[i].written(reference);
    }

    /// Freezes the mutable memtable at the beat at `op` and reserves the
    /// blocks of its part.
    fn freeze(&mut self, op: u64, set: &mut FreeSet, manifest: &Manifest) -> Result<(), NoSpace> {
        assert!(self.flush.is_none(), "the last flush is finished");
        let memtable = self.memtables.mutable();
        if memtable.is_empty() {
            return Ok(());
        }
        let rows = u64::from(memtable.len());
        // The memtable's rows are each key, `_ts` and the table row, so its
        // bytes and 2 of key length a row are the part's plain bytes.
        let plain = memtable.rows_size() + 2 * rows;
        let blocks =
            (self.schema.blocks_within(1, rows, plain)).min(self.schema.blocks_max(rows) + 1);
        let reservation = manifest.reserve(set, blocks)?;
        self.memtables.freeze();
        self.floor = self
            .mutable
            .timestamp_max
            .checked_add(1)
            .expect("a timestamp");
        self.flush = Some(Flush {
            rows: std::mem::take(&mut self.mutable),
            id: part::id(self.id, op, 0, 0),
            reservation,
            next: self.memtables.frozen().expect("frozen").first(),
            encoded: None,
            header: None,
        });
        self.writer.start(0);
        Ok(())
    }

    /// The flush's next step: hands out the next block of the part, encoded
    /// into `block`, a whole block whose header the grid seals, a part
    /// block's identity included, to write ([`Io::Write`]), or encodes one
    /// chunk ([`Io::Chunk`]); `None` once every block is written. Hand the
    /// grid's reference of a block to [`Tree::written`] before the next
    /// step.
    pub fn step(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Option<Io> {
        assert_eq!(block.len(), BLOCK_SIZE);
        let flush = self.flush.as_mut()?;
        assert!(flush.encoded.is_none(), "the last block is written");
        if flush.header.is_some() {
            return None;
        }
        let writer = &mut self.writer;
        let kind = if let Some(index) = writer.block(&mut block[HEADER_SIZE..]) {
            grid::identify(block, flush.id, index);
            BlockType::PartData
        } else if writer.pass() == Pass::Blocks {
            writer.header(&mut block[HEADER_SIZE..]);
            BlockType::PartHeader
        } else {
            let memtable = self.memtables.frozen().expect("frozen");
            while let Some((key, row, next)) = memtable.entry(flush.next) {
                let taken = match writer.pass() {
                    Pass::Keys => writer.key(key),
                    // The tree checked every row when it was inserted.
                    _ => writer.row_of(row).expect("a row of the schema"),
                };
                if !taken {
                    writer.seal().expect("a part within its bounds");
                    return Some(Io::Chunk);
                }
                flush.next = next;
            }
            writer.end().expect("a part within its bounds");
            flush.next = memtable.first();
            return Some(Io::Chunk);
        };
        let address = set.acquire_reserved(&mut flush.reservation);
        flush.encoded = Some((address, kind));
        Some(Io::Write(address, kind))
    }

    /// The block [`Tree::step`] encoded was handed to the grid, which
    /// returned `reference`.
    pub fn written(&mut self, reference: Reference) {
        let flush = self.flush.as_mut().expect("a flush");
        let (address, kind) = flush.encoded.take().expect("a block encoded");
        assert_eq!(reference.address, address, "the block encoded");
        match kind {
            BlockType::PartData => self.writer.written(reference),
            _ => flush.header = Some(reference),
        }
    }

    /// The flush's work so far, its part writer's, for tests that bound a
    /// step.
    pub fn work(&self) -> Work {
        self.writer.work()
    }

    /// The compactions' work so far, their writers' and readers', for tests
    /// that bound a step.
    pub fn compact_work(&self) -> Work {
        self.compactions
            .iter()
            .map(Compaction::work)
            .fold(Work::default(), |a, b| Work {
                chunks: a.chunks + b.chunks,
                bytes: a.bytes + b.bytes,
                hashes: a.hashes + b.hashes,
            })
    }

    /// Finishes the flush, whose every block must be written and complete:
    /// adds its part to level 0 and drops its memtable. Returns
    /// [`manifest::Full`] and changes nothing when the manifest has no room.
    /// The checkpoint calls it after the beat's flush, so no reservation
    /// spans it.
    pub fn finish(
        &mut self,
        set: &mut FreeSet,
        manifest: &mut Manifest,
    ) -> Result<(), manifest::Full> {
        let Some(flush) = &self.flush else {
            return Ok(());
        };
        let header = flush.header.expect("every block of the flush is written");
        let memtable = self.memtables.frozen().expect("frozen");
        let part = self.writer.part();
        assert_eq!(part.rows, u64::from(memtable.len()), "every row is written");
        // An overwritten key keeps only its newest row, so the oldest
        // write's timestamp may be gone; the newest write's stays.
        assert!(part.ts_min >= flush.rows.timestamp_min);
        assert_eq!(part.ts_max, flush.rows.timestamp_max);
        manifest.add(Part {
            tree: self.id,
            level: 0,
            key_min: part.key_min.clone(),
            key_max: part.key_max.clone(),
            timestamp_min: part.ts_min,
            timestamp_max: part.ts_max,
            size: (part.blocks.len() as u64 + 1) * BLOCK_SIZE as u64,
            header,
        })?;
        let flush = self.flush.take().expect("a flush");
        set.forfeit(flush.reservation);
        self.memtables.release();
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::BTreeMap;

    use granite_base::checksum::checksum;
    use granite_io::memory::SplitMix64;
    use granite_storage::grid::HEADER_SIZE;
    use granite_storage::growth::GridSize;

    use granite_columnar::codec::{Kind, Type};
    use granite_columnar::filter::{self, LINE, LINES_PER_BLOCK};
    use granite_columnar::part::{CONTENT_SIZE, Header, Layout};

    use super::*;

    const INTERVAL: u64 = 4;

    /// The schema of the tests' trees: one Bytes column of up to 30,000
    /// bytes.
    pub(crate) fn schema() -> Schema {
        let bytes = Type {
            kind: Kind::Bytes(30_000),
            nullable: false,
        };
        Schema::new(0, &[bytes], Layout::Row)
    }

    /// The row of [`schema`] whose column holds `raw`.
    pub(crate) fn encoded(raw: &[u8]) -> Vec<u8> {
        static SCHEMA: std::sync::OnceLock<Schema> = std::sync::OnceLock::new();
        let mut out = Vec::new();
        SCHEMA.get_or_init(schema).table_row(&[Some(raw)], &mut out);
        out
    }

    /// Tree `id` of rows of [`schema`].
    pub(crate) fn test_tree(id: u32, capacity: u32, rows_max: u64) -> Tree {
        Tree::new(id, schema(), capacity, INTERVAL, rows_max)
    }

    /// Blocks written, by address: their type and their bytes, a whole
    /// block whose header holds what the tree put there (a data block's
    /// identity), not sealed.
    pub(crate) type Disk = BTreeMap<u64, (BlockType, Vec<u8>)>;

    pub(crate) fn free_set() -> FreeSet {
        let step = FORMAT.grid_growth_step;
        let mut set = FreeSet::new(GridSize::new(0, step));
        set.grown();
        set
    }

    /// The checksum of a block's reference. Under Miri, where the checksum of a
    /// 128 KiB block takes seconds, its first 16 bytes and its length stand
    /// in: the test's disk keeps the exact bytes, and the tree checks no
    /// checksum.
    pub(crate) fn sum(content: &[u8]) -> u128 {
        if cfg!(miri) {
            u128::from_le_bytes(content[..16].try_into().expect("16 bytes")) ^ content.len() as u128
        } else {
            checksum(content)
        }
    }

    /// Checks that one step, which took the work from `before` to `after`,
    /// handled at most one chunk or block: one chunk encoded or loaded or
    /// one key index block searched; at most a chunk's values taken and a
    /// block's bytes read, and the hashes of about two filter blocks' keys.
    pub(crate) fn bounded(before: Work, after: Work) {
        let keys = (LINES_PER_BLOCK * LINE * 8) as u64 / filter::BITS_PER_KEY;
        assert!(after.chunks - before.chunks <= 1, "{before:?} to {after:?}");
        assert!(
            after.bytes - before.bytes <= 2 * CONTENT_SIZE as u64,
            "{before:?} to {after:?}"
        );
        assert!(
            after.hashes - before.hashes <= 2 * keys + keys / 10,
            "{before:?} to {after:?}"
        );
    }

    /// Runs up to `steps` steps of the flush, writing to `disk`, each
    /// [`bounded`].
    pub(crate) fn drive(tree: &mut Tree, set: &mut FreeSet, disk: &mut Disk, steps: u64) {
        for _ in 0..steps {
            let mut block = vec![0; BLOCK_SIZE];
            let before = tree.work();
            let step = tree.step(set, &mut block);
            bounded(before, tree.work());
            let (address, kind) = match step {
                None => return,
                Some(Io::Chunk) => continue,
                Some(Io::Write(address, kind)) => (address, kind),
                Some(Io::Read(..)) => unreachable!("a flush reads nothing"),
            };
            let reference = Reference {
                address,
                checksum: sum(&block[16..]),
            };
            assert!(disk.insert(address, (kind, block)).is_none());
            tree.written(reference);
        }
    }

    /// Runs up to `steps` compaction steps, reading from and writing to
    /// `disk`, each [`bounded`]; returns whether steps were left.
    pub(crate) fn compact(tree: &mut Tree, set: &mut FreeSet, disk: &mut Disk, steps: u64) -> bool {
        for _ in 0..steps {
            let mut block = vec![0; BLOCK_SIZE];
            let before = tree.compact_work();
            let step = tree.compact_step(set, &mut block);
            bounded(before, tree.compact_work());
            match step.expect("parts of the format") {
                None => return false,
                Some(Io::Chunk) => {}
                Some(Io::Read(reference, kind)) => {
                    let (stored, block) = &disk[&reference.address];
                    assert_eq!((*stored, sum(&block[16..])), (kind, reference.checksum));
                    tree.compact_read(set, &block[HEADER_SIZE..])
                        .expect("parts of the format");
                }
                Some(Io::Write(address, kind)) => {
                    let reference = Reference {
                        address,
                        checksum: sum(&block[16..]),
                    };
                    assert!(disk.insert(address, (kind, block)).is_none());
                    tree.compact_written(reference);
                }
            }
        }
        true
    }

    /// Every row of `tree` a scan reads from `disk`.
    pub(crate) fn scan_all(
        tree: &Tree,
        manifest: &Manifest,
        disk: &Disk,
    ) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut scan = crate::scan::Scan::new(tree);
        let all = (std::ops::Bound::Unbounded, std::ops::Bound::Unbounded);
        scan.start(tree, manifest, all, 0..=u64::MAX);
        let mut rows = Vec::new();
        loop {
            match scan.step(manifest) {
                crate::scan::Step::Row(k, v) => rows.push((k.to_vec(), v.to_vec())),
                crate::scan::Step::Read(reference, _) => {
                    let content = &disk[&reference.address].1[HEADER_SIZE..];
                    scan.read(manifest, content).unwrap();
                }
                crate::scan::Step::Chunk => {}
                crate::scan::Step::End => return rows,
                step => panic!("{step:?}"),
            }
        }
    }

    /// The rows of `part`, read from `disk`, each key and its values
    /// without `_ts`.
    pub(crate) fn read(disk: &Disk, part: &Part) -> Vec<(Vec<u8>, Vec<u8>)> {
        let (kind, header) = &disk[&part.header.address];
        assert_eq!(*kind, BlockType::PartHeader);
        let header = Header::decode(&header[HEADER_SIZE..]).expect("a part header");
        let blocks: Vec<&[u8]> = header
            .blocks
            .iter()
            .map(|reference| {
                let (kind, block) = &disk[&reference.address];
                assert_eq!(
                    (*kind, sum(&block[16..])),
                    (BlockType::PartData, reference.checksum)
                );
                &block[HEADER_SIZE..]
            })
            .collect();
        let rows = header.rows(&blocks, &[]).expect("a part of the format");
        assert_eq!(rows.len() as u64, header.rows);
        rows.into_iter()
            .map(|(k, v)| (k, v[TS..].to_vec()))
            .collect()
    }

    /// A random workload of `ops` ops, a multiple of [`INTERVAL`], on two
    /// trees of parts of at most `rows_max` rows: rows of up to `value_max`
    /// bytes of value, a beat every half [`INTERVAL`], compactions started
    /// after it but at the last op, and the last flushes finished at the
    /// end. Between ops each tree runs a number of flush and compaction
    /// steps drawn from `schedule`, trees in an order drawn from it too, all
    /// steps before the beat that needs them; schedule 0 runs exactly the
    /// quota of compaction steps instead and checks that it suffices, and
    /// that no level holds more than its bound. Returns the (op, tree) of
    /// each flush started, the model of each tree, the manifest, the blocks
    /// written and the free set's free blocks.
    #[allow(clippy::type_complexity, reason = "a test's results")]
    fn run(
        seed: u64,
        schedule: u64,
        ops: u64,
        value_max: u64,
        rows_max: u64,
    ) -> (
        Vec<(u64, u32)>,
        [BTreeMap<Vec<u8>, Vec<u8>>; 2],
        Manifest,
        Disk,
        u64,
    ) {
        let mut random = SplitMix64(seed);
        let mut steps = SplitMix64(schedule);
        let mut trees = [0, 1].map(|id| test_tree(id, 1_000_000, rows_max));
        let mut set = free_set();
        let mut manifest = Manifest::new(1_000);
        let mut disk = Disk::new();
        let mut models = [BTreeMap::new(), BTreeMap::new()];
        let mut flushes = Vec::new();
        for op in 1..=ops {
            for _ in 0..random.next_u64() % 4 {
                let t = (random.next_u64() % 2) as usize;
                let key = (random.next_u64() % 200).to_be_bytes().to_vec();
                let value = encoded(&vec![op as u8; (random.next_u64() % value_max) as usize]);
                trees[t].insert(&key, &value, op).unwrap();
                models[t].insert(key, value);
            }
            for _ in 0..4 {
                let t = (steps.next_u64() % 2) as usize;
                drive(&mut trees[t], &mut set, &mut disk, steps.next_u64() % 2);
                let quota = trees[t].quota();
                let count = if schedule == 0 {
                    0
                } else {
                    steps.next_u64() % quota
                };
                compact(&mut trees[t], &mut set, &mut disk, count);
            }
            let beat = op.is_multiple_of(INTERVAL);
            let half = op.is_multiple_of(INTERVAL / 2);
            for tree in &mut trees {
                if schedule == 0 {
                    let quota = tree.quota();
                    compact(tree, &mut set, &mut disk, quota);
                    let mut block = vec![0; BLOCK_SIZE];
                    if half {
                        assert!(
                            tree.compact_step(&mut set, &mut block).unwrap().is_none(),
                            "the quota suffices"
                        );
                    }
                }
                drive(tree, &mut set, &mut disk, if beat { u64::MAX } else { 0 });
                compact(tree, &mut set, &mut disk, if half { u64::MAX } else { 0 });
                let before = disk.len();
                tree.beat(op, &mut set, &mut manifest).unwrap();
                assert_eq!(disk.len(), before, "a beat writes nothing");
                if op < ops {
                    tree.compact(op, &mut set, &manifest).unwrap();
                }
                if tree.flushing() && beat {
                    flushes.push((op, tree.id));
                }
                for level in 0..LEVELS {
                    let parts = manifest.level(tree.id, level).count();
                    assert!(
                        parts <= compaction::parts_bound(level),
                        "level {level}: {parts} parts"
                    );
                }
            }
        }
        assert!(ops.is_multiple_of(INTERVAL));
        for tree in &mut trees {
            drive(tree, &mut set, &mut disk, u64::MAX);
            tree.finish(&mut set, &mut manifest).unwrap();
            assert!(tree.memtables().0.is_empty() && !tree.flushing());
        }
        (flushes, models, manifest, disk, set.free())
    }

    #[test]
    fn a_flushed_part_holds_the_memtable_rows_in_order() {
        let mut tree = test_tree(3, 1_000_000, rows_limit(&schema()));
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        let mut model = BTreeMap::new();
        let count = if cfg!(miri) { 1_200 } else { 3_000 };
        for i in 0u64..count {
            let key = (i * 7919 % 3_001).to_be_bytes();
            let value = encoded(&vec![i as u8; (i % 300) as usize]);
            tree.insert(&key, &value, 10 + i).unwrap();
            model.insert(key.to_vec(), value);
        }
        tree.beat(4, &mut set, &mut manifest).unwrap();
        assert!(tree.flushing() && manifest.is_empty());
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        assert!(disk.len() > 2, "several data blocks");
        tree.beat(8, &mut set, &mut manifest).unwrap();
        assert!(!tree.flushing() && tree.memtables().1.is_none());
        let part = manifest.parts().next().unwrap().clone();
        let rows = read(&disk, &part);
        assert_eq!(rows, model.into_iter().collect::<Vec<_>>());
        assert_eq!(
            (
                part.level,
                part.tree,
                part.timestamp_min,
                part.timestamp_max
            ),
            (0, 3, 10, 9 + count)
        );
        assert_eq!(
            (&part.key_min, &part.key_max),
            (&rows[0].0, &rows[rows.len() - 1].0)
        );
        assert_eq!(part.size, disk.len() as u64 * BLOCK_SIZE as u64);
    }

    #[test]
    fn an_empty_memtable_produces_no_part() {
        let mut tree = test_tree(0, 60_000, rows_limit(&schema()));
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        let free = set.free();
        for op in 1..=12 {
            tree.beat(op, &mut set, &mut manifest).unwrap();
            assert!(!tree.flushing());
            drive(&mut tree, &mut set, &mut disk, u64::MAX);
        }
        assert!(manifest.is_empty() && disk.is_empty());
        assert_eq!(set.free(), free);
        // An overwritten key leaves one row; the tree still flushes it.
        tree.insert(b"k", &encoded(b"1"), 1).unwrap();
        tree.insert(b"k", &encoded(b"2"), 2).unwrap();
        tree.beat(16, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        tree.beat(20, &mut set, &mut manifest).unwrap();
        let part = manifest.parts().next().unwrap();
        assert_eq!(read(&disk, part), [(b"k".to_vec(), encoded(b"2"))]);
    }

    #[test]
    fn writes_are_accepted_during_a_flush() {
        let mut tree = test_tree(0, 1_000_000, rows_limit(&schema()));
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        // Under Miri, rows enough that one step leaves the flush under way.
        let rows = if cfg!(miri) { 250 } else { 1_000 };
        for i in 0u64..rows {
            tree.insert(&i.to_be_bytes(), &encoded(&[1; 200]), 1)
                .unwrap();
        }
        tree.beat(4, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, 1);
        assert!(tree.flushing(), "one step leaves the flush under way");
        // Mid-flush: a new key and an overwrite of a key being flushed.
        tree.insert(b"new", &encoded(b"x"), 5).unwrap();
        tree.insert(&7u64.to_be_bytes(), &encoded(b"y"), 5).unwrap();
        assert_eq!(tree.get(b"new"), Some(&encoded(b"x")[..]));
        assert_eq!(tree.get(&7u64.to_be_bytes()), Some(&encoded(b"y")[..]));
        assert_eq!(tree.get(&8u64.to_be_bytes()), Some(&encoded(&[1; 200])[..]));
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        tree.beat(8, &mut set, &mut manifest).unwrap();
        assert_eq!(tree.get(b"new"), Some(&encoded(b"x")[..]));
        assert_eq!(tree.get(&7u64.to_be_bytes()), Some(&encoded(b"y")[..]));
        assert_eq!(tree.get(&8u64.to_be_bytes()), None, "in the part now");
        let part = manifest.parts().next().unwrap();
        assert_eq!(read(&disk, part).len() as u64, rows);
    }

    #[test]
    fn two_instances_write_the_same_blocks_however_their_steps_fall() {
        let (workloads, ops) = if cfg!(miri) { (1, 8) } else { (100, 120) };
        let mut blocks = 0;
        for seed in 0..workloads {
            let value_max = [10, 2_000, 30_000][(seed % 3) as usize];
            let (flushes, models, manifest, disk, free) = run(seed, 0, ops, value_max, 16);
            let (other_flushes, _, other, other_disk, other_free) =
                run(seed, seed | 1 << 32, ops, value_max, 16);
            assert_eq!(
                flushes, other_flushes,
                "workload {seed}: flushed at other ops"
            );
            assert!(disk == other_disk, "workload {seed}: the blocks differ");
            assert!(manifest.parts().eq(other.parts()) && free == other_free);
            blocks += disk.len();
            // The parts, newest first per key, give each tree's model.
            for (t, model) in models.iter().enumerate() {
                let mut read_back = BTreeMap::new();
                for part in manifest.parts().filter(|p| p.tree == t as u32) {
                    for (key, value) in read(&disk, part) {
                        read_back.entry(key).or_insert(value);
                    }
                }
                assert_eq!(&read_back, model, "workload {seed} tree {t}");
            }
        }
        println!("{workloads} workloads, {blocks} blocks compared");
    }

    /// Gate 5 of T1.3.10: the compaction of a part entered in the manifest
    /// with a key range narrower than its rows, a clipped part, writes only
    /// the rows inside the range; a range that holds no row leaves no part.
    #[test]
    fn compacting_a_clipped_part_writes_only_its_visible_rows() {
        let key = |i: u64| i.to_be_bytes().to_vec();
        for (min, max) in [(100, 199), (0, 51), (551, 10_000), (101, 101)] {
            let mut tree = test_tree(0, 1_000_000, rows_limit(&schema()));
            let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
            let mut model = BTreeMap::new();
            for i in 0..300 {
                tree.insert(&key(2 * i), &encoded(&[i as u8; 40]), 1)
                    .unwrap();
                model.insert(key(2 * i), encoded(&[i as u8; 40]));
            }
            tree.beat(4, &mut set, &mut manifest).unwrap();
            drive(&mut tree, &mut set, &mut disk, u64::MAX);
            tree.insert(&key(1_000), &encoded(b"newer"), 5).unwrap();
            tree.beat(8, &mut set, &mut manifest).unwrap();
            drive(&mut tree, &mut set, &mut disk, u64::MAX);
            tree.beat(12, &mut set, &mut manifest).unwrap();
            // The older part, clipped, as a move would install it.
            let older = manifest.level(0, 0).next_back().unwrap().clone();
            manifest.remove(&older);
            let clipped = Part {
                key_min: key(min),
                key_max: key(max),
                ..older
            };
            manifest.add(clipped.clone()).unwrap();
            // A lookup in the clipped part finds only its visible rows.
            let keys: Vec<Vec<u8>> = (0..=600)
                .step_by(if cfg!(miri) { 37 } else { 1 })
                .chain([min.saturating_sub(1), min, max, max + 1, 1_000])
                .map(key)
                .collect();
            let mut lookup = crate::lookup::Lookup::new(&tree, keys.len(), 4);
            let mut cache = granite_storage::cache::Cache::new(64);
            let (found, _) =
                crate::lookup::tests::look(&mut lookup, &tree, &manifest, &disk, &mut cache, &keys);
            for (k, row) in keys.iter().zip(found) {
                let expected = match *k == key(1_000) {
                    true => Some(encoded(b"newer")),
                    false => model
                        .get(k)
                        .filter(|_| (key(min)..=key(max)).contains(k))
                        .cloned(),
                };
                assert_eq!(row, expected, "clipped to {min}..={max}, key {k:?}");
            }
            tree.compact(12, &mut set, &manifest).unwrap();
            compact(&mut tree, &mut set, &mut disk, u64::MAX);
            tree.beat(14, &mut set, &mut manifest).unwrap();
            assert!(manifest.level(0, 0).all(|p| *p != clipped), "compacted");
            let outputs: Vec<Part> = manifest.level(0, 1).cloned().collect();
            let rows: Vec<_> = outputs.iter().flat_map(|p| read(&disk, p)).collect();
            let visible: Vec<_> = model
                .range(key(min)..=key(max))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            assert_eq!(rows, visible, "clipped to {min}..={max}");
            assert_eq!(outputs.is_empty(), visible.is_empty());
            for (k, part) in outputs.iter().enumerate() {
                let rows = read(&disk, part);
                assert_eq!(
                    (&part.key_min, &part.key_max),
                    (&rows[0].0, &rows[rows.len() - 1].0)
                );
                // Output k of the compaction at op 12 out of level 0.
                let header = Header::decode(&disk[&part.header.address].1[HEADER_SIZE..]).unwrap();
                for (index, reference) in header.blocks.iter().enumerate() {
                    let block = &disk[&reference.address].1;
                    assert_eq!(block[16..24], part::id(0, 12, 1, k as u32).to_le_bytes());
                    assert_eq!(block[28..32], (index as u32).to_le_bytes());
                }
            }
        }
    }

    /// The reservations of flushes and compactions hold every block they
    /// write, for random schemas in every layout: parts whose constant and
    /// dictionary columns encode far better than their merge, the longest
    /// keys and values, a clipped input, and a merge whose last output has
    /// one row. A block past a reservation stops the test in
    /// `FreeSet::acquire_reserved`; the test also compares each
    /// compaction's blocks written with the blocks it reserved, and the
    /// rows a scan reads after the compactions with the flushed parts'.
    #[test]
    fn reservations_hold_every_block_flushes_and_compactions_write() {
        let cases = if cfg!(miri) { 2 } else { 200 };
        for case in 0..cases {
            let mut random = SplitMix64(0x7135 ^ case << 16);
            let mut pick = |n: u64| random.next_u64() % n;
            let types: Vec<Type> = (0..1 + pick(4))
                .map(|_| {
                    let max = [8, 300, 3_000][pick(3) as usize];
                    let kind = match pick(4) {
                        0 | 1 => Kind::Fixed([1, 2, 4, 8, 16][pick(5) as usize]),
                        2 => Kind::Bytes(max),
                        _ => Kind::String(max),
                    };
                    Type {
                        kind,
                        nullable: pick(4) == 0,
                    }
                })
                .collect();
            let n = types.len() as u16;
            let layout = match pick(3) {
                0 => Layout::Row,
                1 => Layout::Columnar,
                _ => {
                    let k = 1 + pick(u64::from(n)) as u16;
                    let groups = [(0..k).collect::<Vec<u16>>(), (k..n).collect()];
                    Layout::Groups(groups.into_iter().filter(|g| !g.is_empty()).collect())
                }
            };
            let schema = Schema::new(0, &types, layout);
            // At least the 2 rows of the third part.
            let rows_max = (2 + pick(if cfg!(miri) { 20 } else { 200 })).min(rows_limit(&schema));
            let key_len = 8 + pick(KEY_SIZE_MAX as u64 - 7) as usize;
            let key = |i: u64| [vec![0x5a; key_len - 8], i.to_be_bytes().to_vec()].concat();
            // Each column's value: constant `c`, at its longest.
            let row = |c: u8| {
                let cells: Vec<Vec<u8>> = types
                    .iter()
                    .map(|t| {
                        vec![
                            c;
                            t.max()
                                .map_or(t.width() - usize::from(t.nullable), |m| m as usize)
                        ]
                    })
                    .collect();
                let cells: Vec<Option<&[u8]>> = cells.iter().map(|v| Some(&v[..])).collect();
                let mut out = Vec::new();
                schema.table_row(&cells, &mut out);
                out
            };
            let longest = KEY_SIZE_MAX + TS + row(0).len() + 64;
            let capacity = u32::try_from(4 * rows_max as usize * longest + (1 << 21)).unwrap();
            let mut tree = Tree::new(0, schema.clone(), capacity, INTERVAL, rows_max);
            let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(100), Disk::new());
            // Even keys of 1, odd keys of 2, then key 0 and one past the
            // others of 3 and 4: the merge interleaves them.
            let parts: [Vec<(u64, u8)>; 5] = [
                (0..rows_max).map(|i| (2 * i, 1)).collect(),
                (0..rows_max).map(|i| (2 * i + 1, 2)).collect(),
                vec![(0, 3), (2 * rows_max, 4)],
                (0..rows_max).map(|i| (2 * i, 5)).collect(),
                (0..rows_max).map(|i| (2 * i + 1, 6)).collect(),
            ];
            for (p, rows) in parts.iter().enumerate() {
                for &(i, c) in rows {
                    tree.insert(&key(i), &row(c), 1 + 4 * p as u64).unwrap();
                }
                tree.beat(4 + 4 * p as u64, &mut set, &mut manifest)
                    .unwrap();
                drive(&mut tree, &mut set, &mut disk, u64::MAX);
            }
            tree.beat(24, &mut set, &mut manifest).unwrap();
            if case % 3 == 0 {
                // The odd keys' part, clipped to its middle, as a move would install it.
                let older = manifest.level(0, 0).nth(1).unwrap().clone();
                manifest.remove(&older);
                let clipped = Part {
                    key_min: key(rows_max / 2),
                    key_max: key(rows_max + rows_max / 2),
                    ..older
                };
                manifest.add(clipped).unwrap();
            }
            // Each key's row in the newest part whose range holds it.
            let mut model = BTreeMap::new();
            let mut flushed: Vec<Part> = manifest.parts().cloned().collect();
            flushed.sort_by_key(|p| p.timestamp_max);
            for part in &flushed {
                for (k, v) in read(&disk, part) {
                    if part.key_min <= k && k <= part.key_max {
                        model.insert(k, v);
                    }
                }
            }
            let mut compacted = 0;
            for op in (26..60).step_by(2) {
                let available = set.available();
                tree.compact(op, &mut set, &manifest).unwrap();
                let reserved = available - set.available();
                let before = disk.len();
                compact(&mut tree, &mut set, &mut disk, u64::MAX);
                let written = (disk.len() - before) as u64;
                assert!(
                    written <= reserved,
                    "case {case}: {written} blocks written, {reserved} reserved"
                );
                compacted += u64::from(written > 0);
                tree.beat(op, &mut set, &mut manifest).unwrap();
            }
            assert!(compacted >= 3, "case {case}: {compacted} compactions");
            let scanned = scan_all(&tree, &manifest, &disk);
            assert!(
                scanned == model.into_iter().collect::<Vec<_>>(),
                "case {case}: the rows"
            );
            let rows = |p: &Part| {
                Header::decode(&disk[&p.header.address].1[HEADER_SIZE..])
                    .unwrap()
                    .rows
            };
            let single = (1..LEVELS).any(|l| manifest.level(0, l).any(|p| rows(p) == 1));
            assert!(
                case % 3 == 0 || single,
                "case {case}: a merge's last output of one row"
            );
        }
    }

    /// A compaction whose input's header decodes but gives another schema
    /// than the tree's is refused with an error.
    #[test]
    fn a_compaction_refuses_a_part_of_another_schema() {
        let mut tree = test_tree(0, 1_000_000, 8);
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(100), Disk::new());
        let mut op = 0u64;
        while !tree.compactions.iter().any(|c| c.active()) {
            op += 1;
            for i in 0..2 {
                let key = (op * 2 + i).to_be_bytes();
                tree.insert(&key, &encoded(&[op as u8; 100]), op).unwrap();
            }
            if op.is_multiple_of(INTERVAL / 2) {
                drive(&mut tree, &mut set, &mut disk, u64::MAX);
                tree.beat(op, &mut set, &mut manifest).unwrap();
                tree.compact(op, &mut set, &manifest).unwrap();
            }
        }
        for part in manifest.parts() {
            let block = &mut disk.get_mut(&part.header.address).unwrap().1;
            let mut header = Header::decode(&block[HEADER_SIZE..]).unwrap();
            header.schema.version += 1;
            let content = header.encode();
            block[HEADER_SIZE..][..content.len()].copy_from_slice(&content);
        }
        let mut block = vec![0; BLOCK_SIZE];
        let refused = loop {
            match tree.compact_step(&mut set, &mut block) {
                Err(error) => break error,
                Ok(Some(Io::Read(reference, _))) => {
                    let content = &disk[&reference.address].1[HEADER_SIZE..];
                    if let Err(error) = tree.compact_read(&set, content) {
                        break error;
                    }
                }
                step => panic!("{step:?} before reading an input's header"),
            }
        };
        let schema = granite_columnar::part::Error::Corrupt("a part of its tree's schema");
        assert_eq!(refused, schema);
    }

    /// Two trees sharing a free set of `free` blocks, each taking 2 rows
    /// an op of 64 keys into parts of 8 rows, flushing and compacting at
    /// every beat, with a checkpoint of the free set every 30 intervals;
    /// each beat in two parts across the trees when `split`, else whole,
    /// tree by tree. Returns the op of a refusal, if any in `ops` ops, and
    /// the most blocks one interval reserved.
    fn two_trees(free: u64, ops: u64, split: bool) -> (Option<u64>, u64) {
        let mut trees = [0, 1].map(|id| test_tree(id, 1_000_000, 8));
        let mut set = free_set();
        while set.free() > free {
            set.acquire().unwrap();
        }
        let (mut manifest, mut disk) = (Manifest::new(1_000), Disk::new());
        let mut most = 0;
        for op in 1..=ops {
            for (t, tree) in trees.iter_mut().enumerate() {
                for i in 0..2 {
                    let key = ((op * 2 + i) % 64 * 2 + t as u64).to_be_bytes();
                    tree.insert(&key, &encoded(&[op as u8; 100]), op).unwrap();
                }
            }
            if !op.is_multiple_of(INTERVAL / 2) {
                continue;
            }
            for tree in &mut trees {
                drive(tree, &mut set, &mut disk, u64::MAX);
                compact(tree, &mut set, &mut disk, u64::MAX);
            }
            let mut refused = None;
            let available = set.available();
            if split {
                for tree in &mut trees {
                    tree.beat_install(op, &mut set, &mut manifest).unwrap();
                }
                for tree in &mut trees {
                    refused = refused.or(tree.beat_reserve(op, &mut set, &manifest).err());
                }
            } else {
                for tree in &mut trees {
                    refused = refused.or(tree.beat(op, &mut set, &mut manifest).err());
                }
            }
            if op.is_multiple_of(30 * INTERVAL) && refused.is_none() {
                for tree in &mut trees {
                    drive(tree, &mut set, &mut disk, u64::MAX);
                    tree.finish(&mut set, &mut manifest).unwrap();
                }
                set.checkpoint();
                set.checkpoint_durable();
                disk.retain(|&address, _| set.is_acquired(address));
            }
            for tree in &mut trees {
                let compacted = tree.compact(op, &mut set, &manifest);
                refused = refused.or(compacted.err().map(|NoSpace| Refused::NoSpace));
            }
            if refused.is_some() {
                return (Some(op), most);
            }
            if op.is_multiple_of(INTERVAL) {
                most = most.max(available.saturating_sub(set.available()));
            }
        }
        (None, most)
    }

    #[test]
    fn trees_sharing_a_free_set_give_back_reservations_before_any_reserves() {
        // Room for any interval's reservations many times over, not for a
        // checkpoint interval's: the cursor must go back at every beat.
        let ops = if cfg!(miri) { 16 } else { 4 * 30 * INTERVAL };
        let (refused, most) = two_trees(1_400, ops, true);
        assert_eq!(refused, None, "an interval reserved at most {most} blocks");
        assert!(most <= 200, "{most} blocks");
        if !cfg!(miri) {
            // Tree by tree, the second tree's reservation is held while the
            // first reserves, and the cursor runs to the grid's end.
            let (refused, _) = two_trees(1_400, 30 * INTERVAL, false);
            assert!(refused.is_some_and(|op| op < 30 * INTERVAL), "{refused:?}");
        }
    }

    #[test]
    #[should_panic(expected = "timestamps grow, past a frozen memtable's")]
    fn a_write_after_the_beat_at_its_op_is_rejected() {
        let mut tree = test_tree(0, 60_000, rows_limit(&schema()));
        let (mut set, mut manifest) = (free_set(), Manifest::new(10));
        tree.insert(b"a", &encoded(b"1"), 4).unwrap();
        tree.beat(4, &mut set, &mut manifest).unwrap();
        let _ = tree.insert(b"b", &encoded(b"2"), 4);
    }

    #[test]
    fn exhaustion_is_refused_with_a_typed_error_and_changes_nothing() {
        // A full memtable refuses the insert.
        let mut tree = test_tree(0, 4_000, rows_limit(&schema()));
        let mut inserted = 0u32;
        while tree
            .insert(&inserted.to_be_bytes(), &encoded(&[0; 100]), 1)
            .is_ok()
        {
            inserted += 1;
        }
        assert_eq!(tree.insert(b"x", &encoded(&[0; 100]), 1), Err(Full));
        assert_eq!(tree.memtables().0.len(), inserted);

        // A free set without room refuses the beat; it goes ahead once the grid grows.
        let mut set = FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step));
        let mut manifest = Manifest::new(1);
        assert_eq!(tree.beat(4, &mut set, &mut manifest), Err(Refused::NoSpace));
        assert!(!tree.flushing() && tree.memtables().0.len() == inserted);
        set.grown();
        tree.beat(4, &mut set, &mut manifest).unwrap();
        let mut disk = Disk::new();
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        tree.beat(8, &mut set, &mut manifest).unwrap();
        assert_eq!(manifest.len(), 1);

        // A full manifest refuses the beat that would add a part, and keeps the flush.
        tree.insert(b"y", &encoded(b"1"), 9).unwrap();
        tree.beat(12, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        let free = set.free();
        assert_eq!(
            tree.beat(16, &mut set, &mut manifest),
            Err(Refused::ManifestFull)
        );
        assert!(
            tree.flushing() && tree.get(b"y") == Some(&encoded(b"1")[..]) && set.free() == free
        );
        let mut bigger = Manifest::new(2);
        manifest
            .parts()
            .for_each(|p| bigger.add(p.clone()).unwrap());
        tree.beat(16, &mut set, &mut bigger).unwrap();
        assert!(!tree.flushing() && bigger.len() == 2 && tree.get(b"y").is_none());

        // Level 0 is over its target; a free set without room refuses the
        // compaction and keeps nothing of it, one with room starts it.
        let mut empty = FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step));
        assert_eq!(tree.compact(16, &mut empty, &bigger), Err(NoSpace));
        assert!(!tree.compacting() && empty.free() == 0);
        tree.compact(16, &mut set, &bigger).unwrap();
        assert!(tree.compacting());

        // A memtable of `rows_max` rows refuses a new key, not an overwrite.
        let mut tree = test_tree(1, 60_000, 2);
        let (one, two) = (encoded(b"1"), encoded(b"2"));
        tree.insert(b"a", &one, 1).unwrap();
        tree.insert(b"b", &one, 1).unwrap();
        assert_eq!(tree.insert(b"c", &one, 1), Err(Full));
        tree.insert(b"a", &two, 1).unwrap();
        assert_eq!(tree.get(b"a"), Some(&two[..]));
    }
}
