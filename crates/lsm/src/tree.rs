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
use granite_storage::free_set::{FreeSet, Reservation};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};
use granite_storage::growth::NoSpace;

use crate::compaction::{self, Compaction, Io};
use crate::manifest::{self, KEY_SIZE_MAX, LEVELS, Manifest, Part};
use crate::memtable::{Full, Memtable, Memtables};
use crate::part::{self, DATA_BLOCKS_MAX, ROW, SPACE};

/// The longest row a part holds, with its length fields.
pub(crate) const LONGEST: usize = ROW + KEY_SIZE_MAX + FORMAT.row_size_max as usize;
const _: () = assert!(LONGEST < SPACE, "a row fits in a data block");

/// Why a beat did not happen; it changed nothing that a retry repeats.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The free set lacks the blocks for the flush.
    NoSpace,
    /// The manifest has no room for the part.
    ManifestFull,
}

/// The timestamps and the longest row of a memtable's inserts.
#[derive(Clone, Copy, Default)]
struct Rows {
    timestamp_min: u64,
    timestamp_max: u64,
    longest: usize,
}

/// A flush in progress.
struct Flush {
    rows: Rows,
    /// The part's id, from the tree and the op of the beat.
    id: u64,
    reservation: Reservation,
    /// The next row to write, `0` once every row is.
    next: usize,
    /// The rows in the data blocks encoded so far.
    count: u64,
    /// The block encoded and not yet written.
    encoded: Option<(u64, BlockType)>,
    key_max: Vec<u8>,
    header: Option<Reference>,
}

/// One LSM tree: its memtables and the flush of the frozen one.
pub struct Tree {
    pub(crate) id: u32,
    interval: u64,
    memtables: Memtables,
    mutable: Rows,
    /// The oldest timestamp an insert may have: the newest inserted, and
    /// past the newest of the frozen memtable, so level 0 orders parts by
    /// their newest rows.
    floor: u64,
    flush: Option<Flush>,
    /// The data blocks the flush wrote, in key order.
    data: Vec<Reference>,
    /// Rows a part holds at most, the memtable's too.
    pub(crate) rows_max: u64,
    /// The compactions of a half interval, one per level of its parity, and
    /// the one whose step waits for its block.
    compactions: Vec<Compaction>,
    pending: Option<usize>,
}

/// The most data blocks rows of `total` bytes, none longer than `longest`,
/// take. Each block but the last holds more than `SPACE - longest` bytes,
/// or the row after it would have fit.
fn blocks_max(total: u64, longest: usize) -> u64 {
    assert!(total > 0 && longest <= LONGEST);
    (total - 1) / (SPACE - longest + 1) as u64 + 1
}

impl Tree {
    /// Tree `id`, with two memtables of `capacity` bytes and at most
    /// `rows_max` rows, flushed every `interval` ops, an even number, into
    /// parts of at most `rows_max` rows.
    pub fn new(id: u32, capacity: u32, interval: u64, rows_max: u64) -> Tree {
        assert!(interval > 0 && interval.is_multiple_of(2));
        // A data block holds a row at least.
        assert!((1..=DATA_BLOCKS_MAX as u64).contains(&rows_max));
        // A memtable's rows take fewer bytes in a part than in its arena.
        let data_max = blocks_max(u64::from(capacity), LONGEST);
        assert!(
            data_max <= DATA_BLOCKS_MAX as u64,
            "a part of a full memtable of {capacity} bytes fits its header"
        );
        Tree {
            id,
            interval,
            memtables: Memtables::new(capacity),
            mutable: Rows::default(),
            floor: 0,
            flush: None,
            data: Vec::with_capacity(data_max.min(rows_max) as usize),
            rows_max,
            compactions: (0..LEVELS / 2)
                .map(|_| Compaction::new(id, rows_max))
                .collect(),
            pending: None,
        }
    }

    /// Compaction steps the caller runs after each op: the most steps the
    /// compactions of a half interval take, spread over its ops.
    pub fn quota(&self) -> u64 {
        let half = |parity: u8| -> u64 {
            (parity..LEVELS - 1)
                .step_by(2)
                .map(|level| compaction::steps_max(level, self.rows_max))
                .sum()
        };
        half(0).max(half(1)).div_ceil(self.interval / 2)
    }

    /// Inserts `key` with `value`, written at `timestamp`, no older than any
    /// before, into the mutable memtable, or returns [`Full`] and changes
    /// nothing: when its arena has no room, or when it holds `rows_max`
    /// rows and `key` is new.
    pub fn insert(&mut self, key: &[u8], value: &[u8], timestamp: u64) -> Result<(), Full> {
        assert!(key.len() <= KEY_SIZE_MAX, "a key of {} bytes", key.len());
        assert!(value.len() <= FORMAT.row_size_max as usize);
        assert!(
            timestamp >= self.floor,
            "timestamps grow, past a frozen memtable's"
        );
        let mutable = self.memtables.mutable();
        let first = mutable.is_empty();
        if u64::from(mutable.len()) == self.rows_max && mutable.get(key).is_none() {
            return Err(Full);
        }
        self.memtables.insert(key, value)?;
        self.floor = timestamp;
        if first {
            self.mutable.timestamp_min = timestamp;
        }
        self.mutable.timestamp_max = timestamp;
        self.mutable.longest = self.mutable.longest.max(ROW + key.len() + value.len());
        Ok(())
    }

    /// The newest value of `key` in the memtables, which hold every row not
    /// yet in a part of the manifest.
    pub fn get(&self, key: &[u8]) -> Option<&[u8]> {
        self.memtables.get(key)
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

    /// The beat at `op`, after its writes: at the end of each half
    /// interval, installs the half's compactions, whose steps must all have
    /// run and whose writes must have completed; on every `interval`-th op, then finishes the last flush, whose
    /// steps must all have run too, and starts the next, unless the mutable
    /// memtable is empty. Call [`Tree::compact`] after it.
    pub fn beat(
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
            .map_err(|manifest::Full| Refused::ManifestFull)?;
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
    /// [`Tree::compact_written`], before the next step.
    pub fn compact_step(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Option<Io> {
        assert!(self.pending.is_none(), "the last step is done");
        for (i, compaction) in self.compactions.iter_mut().enumerate() {
            if !compaction.active() {
                continue;
            }
            if let Some(io) = compaction.step(set, block) {
                self.pending = Some(i);
                return Some(io);
            }
        }
        None
    }

    /// The content of the block the last step asked to read, after its grid
    /// header, as the grid verified it.
    pub fn compact_read(&mut self, content: &[u8]) {
        let i = self.pending.take().expect("a step");
        self.compactions[i].read(content);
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
        let total = memtable.rows_size() + ROW as u64 * u64::from(memtable.len());
        let reservation = manifest.reserve(set, blocks_max(total, self.mutable.longest) + 1)?;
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
            count: 0,
            encoded: None,
            key_max: Vec::new(),
            header: None,
        });
        Ok(())
    }

    /// Encodes the flush's next block into `block`, a whole block whose
    /// header the grid seals, a data block's identity included, and returns
    /// the address and type to write it with, or `None` once every block is
    /// written. Hand the grid's reference to [`Tree::written`] before the
    /// next step.
    pub fn step(&mut self, set: &mut FreeSet, block: &mut [u8]) -> Option<(u64, BlockType)> {
        assert_eq!(block.len(), BLOCK_SIZE);
        let flush = self.flush.as_mut()?;
        assert!(flush.encoded.is_none(), "the last block is written");
        if flush.header.is_some() {
            return None;
        }
        let kind = if flush.next != 0 {
            let memtable = self.memtables.frozen().expect("frozen");
            let (next, rows, last) =
                part::encode_data(memtable, flush.next, &mut block[HEADER_SIZE..]);
            grid::identify(block, flush.id, self.data.len() as u32);
            flush.next = next;
            flush.count += u64::from(rows);
            if next == 0 {
                flush.key_max = last.to_vec();
            }
            BlockType::PartData
        } else {
            part::encode_header(flush.count, &self.data, &mut block[HEADER_SIZE..]);
            BlockType::PartHeader
        };
        let address = set.acquire_reserved(&mut flush.reservation);
        flush.encoded = Some((address, kind));
        Some((address, kind))
    }

    /// The block [`Tree::step`] encoded was handed to the grid, which
    /// returned `reference`.
    pub fn written(&mut self, reference: Reference) {
        let flush = self.flush.as_mut().expect("a flush");
        let (address, kind) = flush.encoded.take().expect("a block encoded");
        assert_eq!(reference.address, address, "the block encoded");
        match kind {
            BlockType::PartData => self.data.push(reference),
            _ => flush.header = Some(reference),
        }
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
        assert_eq!(
            flush.count,
            u64::from(memtable.len()),
            "every row is written"
        );
        let first = memtable.first();
        let (key_min, _, _) = memtable.entry(first).expect("a row");
        manifest.add(Part {
            tree: self.id,
            level: 0,
            key_min: key_min.to_vec(),
            key_max: flush.key_max.clone(),
            timestamp_min: flush.rows.timestamp_min,
            timestamp_max: flush.rows.timestamp_max,
            size: (self.data.len() as u64 + 1) * BLOCK_SIZE as u64,
            header,
        })?;
        let flush = self.flush.take().expect("a flush");
        set.forfeit(flush.reservation);
        self.memtables.release();
        self.data.clear();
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

    use super::*;

    const INTERVAL: u64 = 4;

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

    /// Runs up to `steps` steps of the flush, writing to `disk`.
    pub(crate) fn drive(tree: &mut Tree, set: &mut FreeSet, disk: &mut Disk, steps: u64) {
        for _ in 0..steps {
            let mut block = vec![0; BLOCK_SIZE];
            let Some((address, kind)) = tree.step(set, &mut block) else {
                return;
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
    /// `disk`; returns whether steps were left.
    pub(crate) fn compact(tree: &mut Tree, set: &mut FreeSet, disk: &mut Disk, steps: u64) -> bool {
        for _ in 0..steps {
            let mut block = vec![0; BLOCK_SIZE];
            match tree.compact_step(set, &mut block) {
                None => return false,
                Some(Io::Read(reference, kind)) => {
                    let (stored, block) = &disk[&reference.address];
                    assert_eq!((*stored, sum(&block[16..])), (kind, reference.checksum));
                    tree.compact_read(&block[HEADER_SIZE..]);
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

    /// The rows of `part`, read from `disk`.
    fn read(disk: &Disk, part: &Part) -> Vec<(Vec<u8>, Vec<u8>)> {
        let (kind, header) = &disk[&part.header.address];
        assert_eq!(*kind, BlockType::PartHeader);
        let (count, data) = part::header(&header[HEADER_SIZE..]);
        let mut rows = Vec::new();
        for reference in data {
            let (kind, block) = &disk[&reference.address];
            assert_eq!(
                (*kind, sum(&block[16..])),
                (BlockType::PartData, reference.checksum)
            );
            rows.extend(part::rows(&block[HEADER_SIZE..]).map(|(k, v)| (k.to_vec(), v.to_vec())));
        }
        assert_eq!(rows.len() as u64, count);
        rows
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
        let mut trees = [0, 1].map(|id| Tree::new(id, 1_000_000, INTERVAL, rows_max));
        let mut set = free_set();
        let mut manifest = Manifest::new(1_000);
        let mut disk = Disk::new();
        let mut models = [BTreeMap::new(), BTreeMap::new()];
        let mut flushes = Vec::new();
        for op in 1..=ops {
            for _ in 0..random.next_u64() % 4 {
                let t = (random.next_u64() % 2) as usize;
                let key = (random.next_u64() % 200).to_be_bytes().to_vec();
                let value = vec![op as u8; (random.next_u64() % value_max) as usize];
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
                            tree.compact_step(&mut set, &mut block).is_none(),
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
        let mut tree = Tree::new(3, 1_000_000, INTERVAL, DATA_BLOCKS_MAX as u64);
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        let mut model = BTreeMap::new();
        // Two data blocks under Miri, four natively.
        let count = if cfg!(miri) { 1_200 } else { 3_000 };
        for i in 0u64..count {
            let key = (i * 7919 % 3_001).to_be_bytes();
            let value = vec![i as u8; (i % 300) as usize];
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
        let mut tree = Tree::new(0, 60_000, INTERVAL, DATA_BLOCKS_MAX as u64);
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
        tree.insert(b"k", b"1", 1).unwrap();
        tree.insert(b"k", b"2", 2).unwrap();
        tree.beat(16, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        tree.beat(20, &mut set, &mut manifest).unwrap();
        let part = manifest.parts().next().unwrap();
        assert_eq!(read(&disk, part), [(b"k".to_vec(), b"2".to_vec())]);
    }

    #[test]
    fn writes_are_accepted_during_a_flush() {
        let mut tree = Tree::new(0, 1_000_000, INTERVAL, DATA_BLOCKS_MAX as u64);
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        for i in 0u64..1_000 {
            tree.insert(&i.to_be_bytes(), &[1; 200], 1).unwrap();
        }
        tree.beat(4, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, 1);
        // Mid-flush: a new key and an overwrite of a key being flushed.
        tree.insert(b"new", b"x", 5).unwrap();
        tree.insert(&7u64.to_be_bytes(), b"y", 5).unwrap();
        assert_eq!(tree.get(b"new"), Some(&b"x"[..]));
        assert_eq!(tree.get(&7u64.to_be_bytes()), Some(&b"y"[..]));
        assert_eq!(tree.get(&8u64.to_be_bytes()), Some(&[1; 200][..]));
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        tree.beat(8, &mut set, &mut manifest).unwrap();
        assert_eq!(tree.get(b"new"), Some(&b"x"[..]));
        assert_eq!(tree.get(&7u64.to_be_bytes()), Some(&b"y"[..]));
        assert_eq!(tree.get(&8u64.to_be_bytes()), None, "in the part now");
        let part = manifest.parts().next().unwrap();
        assert_eq!(read(&disk, part).len(), 1_000);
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
            let mut tree = Tree::new(0, 1_000_000, INTERVAL, DATA_BLOCKS_MAX as u64);
            let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
            let mut model = BTreeMap::new();
            for i in 0..300 {
                tree.insert(&key(2 * i), &[i as u8; 40], 1).unwrap();
                model.insert(key(2 * i), vec![i as u8; 40]);
            }
            tree.beat(4, &mut set, &mut manifest).unwrap();
            drive(&mut tree, &mut set, &mut disk, u64::MAX);
            tree.insert(&key(1_000), b"newer", 5).unwrap();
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
                let (_, data) = part::header(&disk[&part.header.address].1[HEADER_SIZE..]);
                for (index, reference) in data.enumerate() {
                    let block = &disk[&reference.address].1;
                    assert_eq!(block[16..24], part::id(0, 12, 1, k as u32).to_le_bytes());
                    assert_eq!(block[28..32], (index as u32).to_le_bytes());
                }
            }
        }
    }

    #[test]
    #[should_panic(expected = "timestamps grow, past a frozen memtable's")]
    fn a_write_after_the_beat_at_its_op_is_rejected() {
        let mut tree = Tree::new(0, 60_000, INTERVAL, DATA_BLOCKS_MAX as u64);
        let (mut set, mut manifest) = (free_set(), Manifest::new(10));
        tree.insert(b"a", b"1", 4).unwrap();
        tree.beat(4, &mut set, &mut manifest).unwrap();
        let _ = tree.insert(b"b", b"2", 4);
    }

    #[test]
    fn exhaustion_is_refused_with_a_typed_error_and_changes_nothing() {
        // A full memtable refuses the insert.
        let mut tree = Tree::new(0, 4_000, INTERVAL, DATA_BLOCKS_MAX as u64);
        let mut inserted = 0u32;
        while tree.insert(&inserted.to_be_bytes(), &[0; 100], 1).is_ok() {
            inserted += 1;
        }
        assert_eq!(tree.insert(b"x", &[0; 100], 1), Err(Full));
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
        tree.insert(b"y", b"1", 9).unwrap();
        tree.beat(12, &mut set, &mut manifest).unwrap();
        drive(&mut tree, &mut set, &mut disk, u64::MAX);
        let free = set.free();
        assert_eq!(
            tree.beat(16, &mut set, &mut manifest),
            Err(Refused::ManifestFull)
        );
        assert!(tree.flushing() && tree.get(b"y") == Some(&b"1"[..]) && set.free() == free);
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
        let mut tree = Tree::new(1, 60_000, INTERVAL, 2);
        tree.insert(b"a", b"1", 1).unwrap();
        tree.insert(b"b", b"1", 1).unwrap();
        assert_eq!(tree.insert(b"c", b"1", 1), Err(Full));
        tree.insert(b"a", b"2", 1).unwrap();
        assert_eq!(tree.get(b"a"), Some(&b"2"[..]));
    }
}
