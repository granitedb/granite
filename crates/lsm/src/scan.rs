//! Range scans (document 01 section 4, Read paths): one sorted view of a
//! tree's memtables and parts, the newest row of each key.
//!
//! [`Scan::start`] pins a snapshot: the parts of the manifest whose key
//! range meets the scan's and whose timestamps meet its time range, and a
//! copy of the memtables' rows in the range, the memtable delta of
//! document 05 section 4. A write, flush or compaction after that changes
//! nothing the scan returns, and a part outside the ranges is never opened.
//! The sources are merged k ways, newest first on equal keys: the
//! memtables, the parts of level 0 newest first, then one source per deeper
//! level, whose parts are disjoint and read in key order. A part shows only
//! its rows inside its manifest key range, which clips a part a move
//! installed (document 01 section 4, Relocatable parts).
//!
//! It does no I/O. [`Scan::step`] returns the next row, or a block to read
//! and hand to [`Scan::read`], or loads one chunk. A step merges one row,
//! or loads one chunk, or reads one key index block, so the caller yields
//! between steps as its slice allows. A part is entered through its key
//! index at the range's first key. After [`Scan::start`] it allocates
//! nothing.
//!
//! A snapshot lasts one checkpoint interval. A part a compaction removes
//! is released, and a released block is reused only after the next
//! checkpoint is durable (document 01 section 2, Free set). So once a
//! checkpoint has started since the scan did, a step returns
//! [`Step::Expired`] instead of asking for a block, and [`Scan::read`]
//! drops the bytes of a read that completes after it with [`Expired`]: a
//! read issued before the checkpoint may complete after a write to the
//! reused block. The caller starts a new scan after the last key it got,
//! and gets every later row once. Holding released blocks back for open
//! scans would make the free set, and so the grid, differ between replicas.

use std::iter::Peekable;
use std::ops::{Bound, RangeInclusive};

use granite_columnar::part::Error;
use granite_storage::grid::{BlockType, Reference};

use crate::compaction::parts_bound;
use crate::manifest::{KEY_SIZE_MAX, LEVELS, Manifest};
use crate::memtable::Memtable;
use crate::reader::{Next, Source};
use crate::tree::{TS, Tree};

/// The sources a scan merges: the memtables, the parts of level 0, and
/// each deeper level.
const SOURCES: usize = 1 + parts_bound(0) + LEVELS as usize - 1;
/// A key no key of a tree sorts after.
const MAX: [u8; KEY_SIZE_MAX] = [0xff; KEY_SIZE_MAX];

/// What a step gives the caller.
#[derive(Debug, PartialEq, Eq)]
pub enum Step<'a> {
    /// The next key in order and its newest value, without its `_ts`.
    Row(&'a [u8], &'a [u8]),
    /// Read the block and hand its content to [`Scan::read`], which drops
    /// it if a checkpoint started meanwhile: the block may have been reused.
    /// A read of an expired scan that fails is not damage.
    Read(Reference, BlockType),
    /// The step loaded a chunk, or read a key index block it holds: step
    /// again.
    Chunk,
    /// A part breaks the format: it is refused, never misread, and the scan
    /// returns nothing more.
    Corrupt(Error),
    /// Every row in the range is returned.
    End,
    /// A checkpoint started since [`Scan::start`]: the snapshot's blocks may
    /// be reused once it is durable.
    Expired,
}

/// A checkpoint started since the scan did, so the block read may have been
/// reused; its bytes are dropped and the scan returns nothing more.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Expired;

/// A range scan of one tree, built once with its buffers and started again
/// for each range.
pub struct Scan {
    tree: u32,
    /// The rows of a part and the bytes of a memtable the buffers hold.
    shape: (u64, u32),
    /// The memtables' rows, then the parts of level 0, then levels 1 to 6;
    /// the first `used` are this scan's.
    sources: Vec<Source>,
    used: usize,
    /// The range: `low` excluded if `low_open`, `high` if `high_open`.
    low: Vec<u8>,
    low_open: bool,
    high: Vec<u8>,
    high_open: bool,
    /// The manifest's checkpoints when the scan started.
    epoch: u64,
    /// The source whose block the last step asked to read.
    pending: Option<usize>,
    corrupt: Option<Error>,
    /// [`Scan::finished`] loaded a chunk: the next step reports it.
    chunk: bool,
}

impl Scan {
    /// A scan of `tree`, with room for its memtables' rows and the data
    /// blocks of its parts.
    pub fn new(tree: &Tree) -> Scan {
        // The copy of the memtables' rows: each row takes fewer bytes in it
        // than in a memtable's arena, so the rows of the two memtables take
        // at most twice an arena's capacity, and a start never allocates.
        let (memtable, _) = tree.memtables();
        let sources = (0..SOURCES)
            .map(|i| {
                let memtables = if i == 0 {
                    2 * memtable.capacity() as usize
                } else {
                    0
                };
                Source::new(&tree.schema, tree.rows_max, 1, memtables)
            })
            .collect();
        Scan {
            tree: tree.id,
            shape: (tree.rows_max, memtable.capacity()),
            sources,
            used: 0,
            low: Vec::with_capacity(KEY_SIZE_MAX),
            low_open: false,
            high: Vec::with_capacity(KEY_SIZE_MAX),
            high_open: false,
            epoch: 0,
            pending: None,
            corrupt: None,
            chunk: false,
        }
    }

    /// Pins the snapshot of the rows of `tree` and `manifest` whose keys are
    /// within `keys` and that were written within `timestamps`, and seeks
    /// to the first. A time range selects whole memtables and parts: those
    /// written at some time within it. `tree` may be any tree
    /// of the memtable capacity and part rows of the one the scan was built
    /// for.
    pub fn start(
        &mut self,
        tree: &Tree,
        manifest: &Manifest,
        keys: (Bound<&[u8]>, Bound<&[u8]>),
        timestamps: RangeInclusive<u64>,
    ) {
        assert_eq!(
            (tree.rows_max, tree.memtables().0.capacity()),
            self.shape,
            "the scan's buffers hold the tree's"
        );
        self.pin(
            tree.id,
            tree.memtables_written(),
            manifest,
            keys,
            timestamps,
        );
    }

    /// [`Scan::start`] on tree `tree`, which has no memtables: the tree of a
    /// time bucket that is not open (`crate::segment`).
    pub fn start_closed(
        &mut self,
        tree: u32,
        manifest: &Manifest,
        keys: (Bound<&[u8]>, Bound<&[u8]>),
        timestamps: RangeInclusive<u64>,
    ) {
        self.pin(tree, std::iter::empty(), manifest, keys, timestamps);
    }

    fn pin<'t>(
        &mut self,
        tree: u32,
        memtables: impl Iterator<Item = (&'t Memtable, u64, u64)>,
        manifest: &Manifest,
        keys: (Bound<&[u8]>, Bound<&[u8]>),
        timestamps: RangeInclusive<u64>,
    ) {
        self.tree = tree;
        let bound = |bound: Bound<&[u8]>, unbounded: &[u8], out: &mut Vec<u8>| {
            let (key, open) = match bound {
                Bound::Included(key) => (key, false),
                Bound::Excluded(key) => (key, true),
                Bound::Unbounded => (unbounded, false),
            };
            assert!(key.len() <= KEY_SIZE_MAX, "a key of {} bytes", key.len());
            out.clear();
            out.extend_from_slice(key);
            open
        };
        self.low_open = bound(keys.0, &[], &mut self.low);
        self.high_open = bound(keys.1, &MAX, &mut self.high);
        (self.epoch, self.pending, self.corrupt) = (manifest.checkpoints(), None, None);
        self.chunk = false;
        let empty = self.low > self.high
            || (self.low == self.high && (self.low_open || self.high_open))
            || timestamps.is_empty();

        let within = |min: u64, max: u64| min <= *timestamps.end() && *timestamps.start() <= max;
        let mut memtables = memtables
            .filter(|&(_, min, max)| !empty && within(min, max))
            .map(|(memtable, _, _)| memtable);
        let [newer, older] = [memtables.next(), memtables.next()];
        // shortcut: the copy takes one step of up to two memtables' rows,
        // about 0.35 ms per MiB on a laptop; copy in slices from a pinned
        // memtable view if memtables grow past a few MiB.
        // Out of its source while the memtables' rows are copied into it.
        let mut buffer = std::mem::take(self.sources[0].buffer());
        let capacity = buffer.capacity();
        buffer.clear();
        let (mut newer, mut older) = (self.rows(newer), self.rows(older));
        let mut count = 0u32;
        loop {
            let row = match (newer.peek(), older.peek()) {
                (None, None) => break,
                (Some(_), None) => newer.next(),
                (None, Some(_)) => older.next(),
                (Some(a), Some(b)) if a.0 < b.0 => newer.next(),
                (Some(a), Some(b)) if a.0 > b.0 => older.next(),
                // The same key: the mutable memtable's row is newer.
                (Some(_), Some(_)) => {
                    older.next();
                    newer.next()
                }
            };
            let (key, value) = row.expect("a row");
            buffer.extend_from_slice(&u16::try_from(key.len()).expect("a key").to_le_bytes());
            buffer.extend_from_slice(&u32::try_from(value.len()).expect("a value").to_le_bytes());
            buffer.extend_from_slice(key);
            buffer.extend_from_slice(value);
            count += 1;
        }
        drop((newer, older));
        assert_eq!(buffer.capacity(), capacity, "the memtables' rows fit");
        *self.sources[0].buffer() = buffer;
        self.sources[0].preload(count);

        self.used = 1;
        if empty {
            return;
        }
        let (low, high) = (&self.low[..], &self.high[..]);
        let parts = |level| {
            manifest
                .overlapping(self.tree, level, low, high)
                .filter(|p| within(p.timestamp_min, p.timestamp_max))
        };
        let open = self.low_open;
        for part in parts(0) {
            assert!(self.used <= parts_bound(0), "level 0 within its bound");
            self.sources[self.used].start([part], low, open);
            self.used += 1;
        }
        for level in 1..LEVELS {
            self.sources[self.used].start(parts(level), low, open);
            self.used += 1;
        }
    }

    /// The rows of `memtable` in the range.
    fn rows<'a>(
        &'a self,
        memtable: Option<&'a Memtable>,
    ) -> Peekable<impl Iterator<Item = (&'a [u8], &'a [u8])>> {
        memtable
            .into_iter()
            .flat_map(|m| m.iter_from(&self.low))
            .skip_while(|(key, _)| below(key, &self.low, self.low_open))
            .take_while(|(key, _)| !above(key, &self.high, self.high_open))
            .peekable()
    }

    /// The next step: a row, a block to read first, a chunk loaded, or the
    /// end.
    pub fn step(&mut self, manifest: &Manifest) -> Step<'_> {
        assert!(self.pending.is_none(), "the block asked for is read");
        assert!(self.used > 0, "the scan is started");
        if let Some(error) = self.corrupt {
            return Step::Corrupt(error);
        }
        if self.expired(manifest) {
            return Step::Expired;
        }
        if std::mem::take(&mut self.chunk) {
            return Step::Chunk;
        }
        for (i, source) in self.sources[..self.used].iter_mut().enumerate() {
            match source.next() {
                Ok(Next::Ready) => {}
                Ok(Next::Read(reference, kind)) => {
                    self.pending = Some(i);
                    return Step::Read(reference, kind);
                }
                Ok(Next::Chunk) => return Step::Chunk,
                Err(error) => {
                    self.corrupt = Some(error);
                    return Step::Corrupt(error);
                }
            }
        }
        // The first source of the smallest key is its newest.
        let mut best: Option<(usize, &[u8])> = None;
        for (i, source) in self.sources[..self.used].iter().enumerate() {
            if let Some((key, _)) = source.peek()
                && best.is_none_or(|(_, smallest)| key < smallest)
            {
                best = Some((i, key));
            }
        }
        let Some((best, key)) = best else {
            return Step::End;
        };
        if above(key, &self.high, self.high_open) {
            return Step::End;
        }
        let (newer, older) = self.sources[..self.used].split_at_mut(best + 1);
        let (key, _) = newer[best].peek().expect("a row");
        for source in older {
            if source.peek().is_some_and(|(k, _)| k == key) {
                source.advance();
            }
        }
        self.sources[best].advance();
        let (key, value) = self.sources[best].taken();
        Step::Row(key, &value[TS..])
    }

    /// Whether the next step would return [`Step::End`]: no block to read,
    /// no chunk to load and no row left in the range. It does only what the
    /// next step would do.
    pub(crate) fn finished(&mut self) -> bool {
        assert!(self.pending.is_none() && self.used > 0);
        if self.corrupt.is_some() || self.chunk {
            return false;
        }
        for source in &mut self.sources[..self.used] {
            match source.next() {
                Ok(Next::Ready) => {}
                // A read asked for is asked again; work done is reported.
                Ok(Next::Read(..)) => return false,
                Ok(Next::Chunk) => {
                    self.chunk = true;
                    return false;
                }
                Err(error) => {
                    self.corrupt = Some(error);
                    return false;
                }
            }
        }
        let smallest = (self.sources[..self.used].iter())
            .filter_map(|source| source.peek().map(|(key, _)| key))
            .min();
        smallest.is_none_or(|key| above(key, &self.high, self.high_open))
    }

    /// The content of the block the last step asked to read, after its grid
    /// header, as the grid verified it, or [`Expired`] if a checkpoint has
    /// started since the scan did: the block may have been reused. A block
    /// that breaks the part format makes the next step [`Step::Corrupt`].
    pub fn read(&mut self, manifest: &Manifest, content: &[u8]) -> Result<(), Expired> {
        let pending = self.pending.take().expect("a read was asked for");
        if self.expired(manifest) {
            return Err(Expired);
        }
        if let Err(error) = self.sources[pending].read(content) {
            self.corrupt = Some(error);
        }
        Ok(())
    }

    /// Whether a checkpoint has started since the scan did. A block it asked
    /// for that fails its checksum may then have been reused, which is not
    /// damage.
    pub fn expired(&self, manifest: &Manifest) -> bool {
        manifest.checkpoints() != self.epoch
    }

    /// The work of its readers since the scan was built, for tests that
    /// bound a step.
    pub fn work(&self) -> granite_columnar::writer::Work {
        let mut work = granite_columnar::writer::Work::default();
        for source in &self.sources {
            let read = source.work();
            (work.chunks, work.bytes) = (work.chunks + read.chunks, work.bytes + read.bytes);
        }
        work
    }

    /// The parts whose header the scan has read since it started.
    pub fn opened(&self) -> u64 {
        self.sources[..self.used].iter().map(Source::opened).sum()
    }
}

fn below(key: &[u8], low: &[u8], open: bool) -> bool {
    key < low || (open && key == low)
}

fn above(key: &[u8], high: &[u8], open: bool) -> bool {
    key > high || (open && key == high)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::ops::RangeBounds;

    use granite_columnar::part::{CONTENT_SIZE, Header};
    use granite_io::memory::SplitMix64;
    use granite_storage::free_set::FreeSet;
    use granite_storage::grid::HEADER_SIZE;

    use super::*;
    use crate::tree::tests::{Disk, compact, drive, encoded, free_set, test_tree};

    const INTERVAL: u64 = 4;
    type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
    type Found = Vec<(Vec<u8>, Vec<u8>)>;
    type Keys<'a> = (Bound<&'a [u8]>, Bound<&'a [u8]>);

    /// A tree of parts of at most `rows_max` rows on a test disk, with its
    /// model, driven op by op: every half interval the flush and the
    /// compactions run to their end, then the beat, the checkpoint if one
    /// is asked for at a whole interval, and the next compactions.
    struct Shard {
        tree: Tree,
        set: FreeSet,
        manifest: Manifest,
        disk: Disk,
        model: Rows,
        op: u64,
        checkpoint: bool,
    }

    impl Shard {
        fn new(rows_max: u64) -> Shard {
            Shard {
                tree: test_tree(0, 60_000, rows_max),
                set: free_set(),
                manifest: Manifest::new(100),
                disk: Disk::new(),
                model: Rows::new(),
                op: 0,
                checkpoint: false,
            }
        }

        fn op(&mut self, rows: &[(u64, u8)]) {
            self.op += 1;
            for &(key, value) in rows {
                let (key, value) = (
                    key.to_be_bytes().to_vec(),
                    encoded(&vec![value; 1 + value as usize % 20]),
                );
                self.tree.insert(&key, &value, self.op).unwrap();
                self.model.insert(key, value);
            }
            if self.op.is_multiple_of(INTERVAL / 2) {
                let (tree, set, disk) = (&mut self.tree, &mut self.set, &mut self.disk);
                drive(tree, set, disk, u64::MAX);
                compact(tree, set, disk, u64::MAX);
                tree.beat(self.op, set, &mut self.manifest).unwrap();
                if self.checkpoint && self.op.is_multiple_of(INTERVAL) {
                    self.checkpoint = false;
                    drive(tree, set, disk, u64::MAX);
                    tree.finish(set, &mut self.manifest).unwrap();
                    self.durable();
                }
                self.tree
                    .compact(self.op, &mut self.set, &self.manifest)
                    .unwrap();
            }
        }

        /// Writes the manifest's checkpoint and makes it durable.
        fn durable(&mut self) {
            let mut content = vec![0; granite_columnar::part::CONTENT_SIZE];
            self.manifest.checkpoint(&mut self.set).unwrap();
            while self.manifest.tidy(&mut self.set) {}
            while let Some(address) = self.manifest.encode(&mut self.set, &mut content) {
                self.manifest.written(Reference {
                    address,
                    checksum: crate::tree::tests::sum(&content),
                });
            }
            self.set.checkpoint();
            self.set.checkpoint_durable();
        }

        fn scan(&self, keys: Keys, timestamps: RangeInclusive<u64>) -> Scan {
            let mut scan = Scan::new(&self.tree);
            scan.start(&self.tree, &self.manifest, keys, timestamps);
            scan
        }
    }

    /// What [`run`] saw: the rows, the blocks read, and how the scan ended.
    #[derive(Default)]
    struct Seen {
        rows: Found,
        blocks: Vec<u64>,
        end: Option<Step<'static>>,
    }

    /// Runs up to `steps` steps of `scan`, reading from `disk`.
    fn run(scan: &mut Scan, shard: &Shard, seen: &mut Seen, steps: u64) {
        for _ in 0..steps {
            let before = scan.work();
            match scan.step(&shard.manifest) {
                Step::Row(key, value) => seen.rows.push((key.to_vec(), value.to_vec())),
                Step::Read(reference, kind) => {
                    let (stored, content) = &shard.disk[&reference.address];
                    assert_eq!(*stored, kind);
                    seen.blocks.push(reference.address);
                    if scan.read(&shard.manifest, &content[HEADER_SIZE..]).is_err() {
                        seen.end = Some(Step::Expired);
                    }
                }
                Step::Chunk => {}
                Step::Corrupt(error) => panic!("a part of the format: {error:?}"),
                Step::End => seen.end = Some(Step::End),
                Step::Expired => seen.end = Some(Step::Expired),
            }
            crate::tree::tests::bounded(before, scan.work());
            if seen.end.is_some() {
                return;
            }
        }
    }

    fn scan_all(shard: &Shard, keys: Keys) -> Seen {
        let mut scan = shard.scan(keys, 0..=u64::MAX);
        let mut seen = Seen::default();
        run(&mut scan, shard, &mut seen, u64::MAX);
        assert_eq!(seen.end, Some(Step::End));
        seen
    }

    fn expected(model: &Rows, keys: Keys) -> Found {
        model
            .iter()
            .filter(|(k, _)| keys.contains(&k[..]))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    /// Keys 10 to 40 in a part, 20 to 50 overwritten in a newer one, 30 to 60
    /// in the memtables.
    fn layered() -> Shard {
        let mut shard = Shard::new(64);
        for (from, value) in [(10, 1), (20, 2)] {
            shard.op(&(from..=from + 30).map(|k| (k, value)).collect::<Vec<_>>());
            for _ in 0..INTERVAL * 2 - 1 {
                shard.op(&[]);
            }
        }
        shard.op(&(30..=60).map(|k| (k, 3)).collect::<Vec<_>>());
        assert_eq!(shard.manifest.len(), 2);
        shard
    }

    /// A part whose header block is a minimal part's, the format trees
    /// wrote before part format version 5 (its row count as a `u64`, its
    /// data block count as a `u32`, four zero bytes, then each data block's
    /// address and checksum), of the same block types: the header fails to
    /// decode with a typed error, and a scan that meets it returns
    /// [`Step::Corrupt`], never rows read from it.
    #[test]
    fn a_minimal_part_header_is_refused_with_a_typed_error() {
        let mut shard = layered();
        let part = shard.manifest.parts().next().unwrap().clone();
        let header = &shard.disk[&part.header.address].1[HEADER_SIZE..];
        let data = Header::decode(header).unwrap().blocks;
        let minimal = |rows: u64| {
            let mut content = vec![0; CONTENT_SIZE];
            content[..8].copy_from_slice(&rows.to_le_bytes());
            content[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
            for (i, r) in data.iter().enumerate() {
                let at = 16 + 24 * i;
                content[at..at + 8].copy_from_slice(&r.address.to_le_bytes());
                content[at + 8..at + 24].copy_from_slice(&r.checksum.to_le_bytes());
            }
            content
        };
        let typed = |e: Error| matches!(e, Error::Version(_) | Error::Corrupt(_));
        // Row counts whose low bytes read as this version, and others.
        for rows in [1, 4, 5, 31, 1_000, 5 | 1 << 16, u64::from(u16::MAX) + 6] {
            let refused = Header::decode(&minimal(rows)).unwrap_err();
            assert!(typed(refused), "{rows} rows: {refused:?}");
        }
        let block = &mut shard.disk.get_mut(&part.header.address).unwrap().1;
        block[HEADER_SIZE..].copy_from_slice(&minimal(5));
        let mut scan = shard.scan((Bound::Unbounded, Bound::Unbounded), 0..=u64::MAX);
        let refused = loop {
            match scan.step(&shard.manifest) {
                Step::Read(reference, _) => {
                    let content = &shard.disk[&reference.address].1[HEADER_SIZE..];
                    scan.read(&shard.manifest, content).unwrap();
                }
                Step::Corrupt(error) => break error,
                Step::Chunk | Step::Row(..) => {}
                end => panic!("{end:?} past a minimal part"),
            }
        };
        assert!(typed(refused), "{refused:?}");
        assert_eq!(
            scan.step(&shard.manifest),
            Step::Corrupt(refused),
            "and nothing more"
        );
    }

    /// A part whose header decodes but gives another schema than the
    /// tree's: a scan that meets it returns [`Step::Corrupt`].
    #[test]
    fn a_part_of_another_schema_is_refused() {
        let mut shard = layered();
        let part = shard.manifest.parts().next().unwrap().clone();
        let block = &mut shard.disk.get_mut(&part.header.address).unwrap().1;
        let mut header = Header::decode(&block[HEADER_SIZE..]).unwrap();
        header.schema.version += 1;
        let content = header.encode();
        block[HEADER_SIZE..][..content.len()].copy_from_slice(&content);
        let mut scan = shard.scan((Bound::Unbounded, Bound::Unbounded), 0..=u64::MAX);
        let refused = loop {
            match scan.step(&shard.manifest) {
                Step::Read(reference, _) => {
                    let content = &shard.disk[&reference.address].1[HEADER_SIZE..];
                    scan.read(&shard.manifest, content).unwrap();
                }
                Step::Corrupt(error) => break error,
                Step::Chunk | Step::Row(..) => {}
                end => panic!("{end:?} past a part of another schema"),
            }
        };
        assert_eq!(refused, Error::Corrupt("a part of its tree's schema"));
    }

    #[test]
    fn edge_ranges_give_the_model() {
        let shard = layered();
        let key = |k: u64| k.to_be_bytes();
        let [k0, k9, k10, k35, k60, k61, k99] = [0, 9, 10, 35, 60, 61, 99].map(key);
        use Bound::{Excluded as E, Included as I, Unbounded as U};
        let cases: [Keys; 13] = [
            (U, U),
            // Empty ranges.
            (I(&k35), I(&k10)),
            (E(&k35), I(&k35)),
            (I(&k35), E(&k35)),
            (E(&k35), E(&k35)),
            // A single key, in every source, and one that is absent.
            (I(&k35), I(&k35)),
            (I(&k99), I(&k99)),
            // Before the first key and after the last.
            (U, I(&k9)),
            (I(&k0), E(&k10)),
            (E(&k60), U),
            (I(&k61), I(&k99)),
            // The first and the last key.
            (U, I(&k10)),
            (I(&k60), U),
        ];
        assert_eq!(expected(&shard.model, (U, U)).len(), 51);
        // The memtable alone was written at op 17, the parts before.
        let mut scan = shard.scan((U, U), 17..=17);
        let mut seen = Seen::default();
        run(&mut scan, &shard, &mut seen, u64::MAX);
        assert_eq!((seen.rows.len(), scan.opened()), (31, 0));
        for keys in cases {
            assert_eq!(
                scan_all(&shard, keys).rows,
                expected(&shard.model, keys),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn parts_outside_the_ranges_are_never_opened() {
        // Parts of keys 0 to 9, 100 to 109 and 200 to 209, in level 0.
        let mut shard = Shard::new(64);
        for from in [0, 100, 200] {
            shard.op(&(from..from + 10).map(|k| (k, 1)).collect::<Vec<_>>());
            for _ in 0..INTERVAL - 1 {
                shard.op(&[]);
            }
        }
        drive(&mut shard.tree, &mut shard.set, &mut shard.disk, u64::MAX);
        shard
            .tree
            .finish(&mut shard.set, &mut shard.manifest)
            .unwrap();
        let parts: Vec<_> = shard.manifest.level(0, 0).cloned().collect();
        assert_eq!(parts.len(), 3);
        let (low, high) = (103u64.to_be_bytes(), 150u64.to_be_bytes());
        let mut scan = shard.scan(
            (Bound::Included(&low), Bound::Included(&high)),
            0..=u64::MAX,
        );
        let mut seen = Seen::default();
        run(&mut scan, &shard, &mut seen, u64::MAX);
        assert_eq!(seen.rows.len(), 7);
        assert_eq!(scan.opened(), 1, "one part meets the keys");
        let opened = |p: &crate::manifest::Part| seen.blocks.contains(&p.header.address);
        assert_eq!(
            parts.iter().map(opened).collect::<Vec<_>>(),
            [false, true, false]
        );
        // The part of keys 0 to 9 was written at op 1, the others later.
        scan.start(
            &shard.tree,
            &shard.manifest,
            (Bound::Unbounded, Bound::Unbounded),
            0..=1,
        );
        let mut seen = Seen::default();
        run(&mut scan, &shard, &mut seen, u64::MAX);
        assert_eq!(
            (scan.opened(), seen.rows.len()),
            (1, 10),
            "one part meets the times"
        );
    }

    #[test]
    fn a_scan_pinned_before_a_compaction_keeps_its_view_and_blocks() {
        let mut shard = Shard::new(4);
        let mut op = 0;
        while !shard.tree.compacting() {
            op += 1;
            shard.op(&[(op % 6, op as u8)]);
        }
        let before = shard.model.clone();
        let parts: Vec<_> = shard.manifest.parts().cloned().collect();
        let all = (Bound::Unbounded, Bound::Unbounded);
        let (mut first, mut second) =
            (shard.scan(all, 0..=u64::MAX), shard.scan(all, 0..=u64::MAX));
        let (mut seen, mut other) = (Seen::default(), Seen::default());
        run(&mut second, &shard, &mut other, 1);
        // The compaction is installed, overwrites are flushed, and the
        // parts the scans pinned are gone.
        for _ in 0..INTERVAL {
            op += 1;
            shard.op(&[(op % 6, op as u8)]);
            run(&mut first, &shard, &mut seen, 1);
        }
        assert!(
            parts
                .iter()
                .any(|p| !shard.manifest.parts().any(|q| q == p))
        );
        run(&mut first, &shard, &mut seen, u64::MAX);
        assert_eq!(seen.end, Some(Step::End));
        assert_eq!(seen.rows, expected(&before, all));
        assert_ne!(shard.model, before);
        // Released, the blocks it read stay acquired until a checkpoint is
        // durable; a scan still open then has expired.
        assert!(seen.blocks.iter().all(|&b| shard.set.is_acquired(b)));
        shard.checkpoint = true;
        while shard.checkpoint {
            op += 1;
            shard.op(&[(op % 6, op as u8)]);
        }
        assert!(seen.blocks.iter().any(|&b| !shard.set.is_acquired(b)));
        let asked = other.blocks.len();
        run(&mut second, &shard, &mut other, u64::MAX);
        assert_eq!(other.end, Some(Step::Expired));
        assert_eq!(other.blocks.len(), asked, "no block asked for once expired");
    }

    /// A scan whose read is in flight while a checkpoint starts and becomes
    /// durable drops the block with `Expired`; started again after the last
    /// key it returned, it returns every later row once, as the model holds
    /// them then.
    #[test]
    fn an_expired_scan_resumes_after_its_last_key_with_each_row_once() {
        let mut shard = Shard::new(4);
        // Parts of 4 rows in levels 0 and 1, so blocks are asked for between rows.
        let mut op = 0;
        while op < 40 {
            shard.op(&[(op % 24, op as u8)]);
            op += 1;
        }
        let before = shard.model.clone();
        let all = (Bound::Unbounded, Bound::Unbounded);
        let mut scan = shard.scan(all, 0..=u64::MAX);
        let mut rows = Found::new();
        let reference = loop {
            match scan.step(&shard.manifest) {
                Step::Row(key, value) => rows.push((key.to_vec(), value.to_vec())),
                Step::Chunk => {}
                Step::Read(reference, _) if !rows.is_empty() => break reference,
                Step::Read(reference, _) => {
                    let content = &shard.disk[&reference.address].1[HEADER_SIZE..];
                    scan.read(&shard.manifest, content).unwrap();
                }
                end => panic!("{end:?} before a block asked for between rows"),
            }
        };
        // The read is in flight across a checkpoint while writes go on.
        shard.checkpoint = true;
        while shard.checkpoint {
            shard.op(&[(op % 24, op as u8)]);
            op += 1;
        }
        let content = &shard.disk[&reference.address].1[HEADER_SIZE..];
        assert_eq!(scan.read(&shard.manifest, content), Err(Expired));
        assert_eq!(scan.step(&shard.manifest), Step::Expired);
        assert_eq!(rows, expected(&before, all)[..rows.len()]);
        let last = rows.last().unwrap().0.clone();
        let rest = (Bound::Excluded(&last[..]), Bound::Unbounded);
        let mut seen = Seen::default();
        run(
            &mut shard.scan(rest, 0..=u64::MAX),
            &shard,
            &mut seen,
            u64::MAX,
        );
        assert_eq!(seen.end, Some(Step::End));
        assert_eq!(seen.rows, expected(&shard.model, rest));
        rows.extend(seen.rows);
        assert!(
            rows.is_sorted_by(|a, b| a.0 < b.0),
            "each key once, in order"
        );
        assert_eq!(rows.len(), shard.model.len());
    }

    /// Random writes, flushes and compactions, with scans of random ranges
    /// open across them, each stepped a few times after every op: each
    /// returns the model's rows in its range when it started. Smaller under
    /// Miri; the gate's model test is in `granite-sim`.
    #[test]
    fn scans_across_flushes_and_compactions_give_the_model_at_their_start() {
        let (cases, ops) = if cfg!(miri) { (1, 40) } else { (20, 400) };
        let mut random = SplitMix64(0x5ca7);
        let (mut scans, mut during) = (0, 0);
        for _ in 0..cases {
            let mut shard = Shard::new(4);
            let mut open: Vec<(Scan, Seen, Found, u64)> = Vec::new();
            for _ in 0..ops {
                // At most a row per op: an interval's fit a part of 4 rows.
                let rows: Vec<_> = (0..random.next_u64() % 2)
                    .map(|_| (random.next_u64() % 40, random.next_u64() as u8))
                    .collect();
                shard.op(&rows);
                if random.next_u64().is_multiple_of(4) {
                    let [a, b] = [0, 1].map(|_| (random.next_u64() % 44).to_be_bytes());
                    let keys = (
                        Bound::Included(&a.min(b)[..]),
                        Bound::Excluded(&a.max(b)[..]),
                    );
                    let scan = shard.scan(keys, 0..=u64::MAX);
                    open.push((
                        scan,
                        Seen::default(),
                        expected(&shard.model, keys),
                        shard.op,
                    ));
                }
                for (scan, seen, _, _) in &mut open {
                    run(scan, &shard, seen, random.next_u64() % 3);
                }
                open.retain(|(_, seen, want, start)| {
                    let Some(end) = &seen.end else { return true };
                    assert_eq!((end, &seen.rows), (&Step::End, want));
                    scans += 1;
                    during += u64::from(shard.op / (INTERVAL / 2) > start / (INTERVAL / 2));
                    false
                });
            }
        }
        assert!(during > 0, "{scans} scans, {during} across a beat");
    }
}
