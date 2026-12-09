//! The manifest (document 01 section 3, Manifest): which parts exist in which
//! level of which tree, kept in memory and persisted as a log of changes in
//! grid blocks of type `Manifest`.
//!
//! Level 0 may hold overlapping parts; in levels 1 and deeper an assertion
//! rejects any part whose key range meets another's. A lookup visits level 0
//! newest first, by descending timestamp maximum, then one level after the
//! other, and in a level deeper than 0 inspects at most the one part whose
//! range may hold the key.
//!
//! The log does no I/O. Changes since the last checkpoint wait in memory as
//! set differences: a part added and removed in one interval leaves nothing.
//! [`Manifest::checkpoint`] checks the free set has room for them and
//! [`Manifest::encode`] fills each block and takes it from the free set;
//! every block references the one before it, and the superblock keeps the
//! newest. When the log would hold more than twice the blocks its live parts
//! take at most when written once, the checkpoint writes the live parts
//! instead and releases the old log, so the log stays under
//! `2 * ceil(parts / ENTRIES_MIN)` blocks. Each call costs the same however
//! many parts there are: the counts are kept as parts change, a block
//! encodes only its own entries, and the old log and the changes a rewrite
//! drops are let go in steps ([`Manifest::tidy`]). [`Loader`] reads the log back
//! from the newest block; it yields a manifest only after the oldest, so a
//! block that fails its read leaves nothing applied.
//!
//! Everything is kept in ordered maps and encoded in their order, with every
//! unused byte zero, so two instances given the same changes write the same
//! blocks.
//!
//! It also holds the time buckets of segmented tables (document 01 section
//! 5): for each (table, bucket), the tree that holds the bucket's rows,
//! numbered from [`BUCKET_TREES`] up in order of creation. A bucket counts
//! towards the manifest's limit as a part does, and its log entries come
//! before the parts' in every checkpoint. The buckets are a sorted array of
//! 16 bytes each, so a lookup is a binary search.

use std::collections::{BTreeMap, BTreeSet};
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::ops::RangeInclusive;

use granite_base::constants::FORMAT;
use granite_storage::free_set::{FreeSet, Reservation};
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE, Reference};
use granite_storage::growth::NoSpace;

/// Levels of a tree: level 0, whose parts may overlap, and 1 to 6.
pub const LEVELS: u8 = 7;
/// Longest key a part's range may have: the largest primary key between a
/// 64-bit token and a 64-bit timestamp (document 01 section 3, Keys).
// shortcut: secondary index keys (document 01 section 6) may be longer;
// raise this when their encoding is fixed.
pub const KEY_SIZE_MAX: usize = FORMAT.primary_key_size_max as usize + 16;

// The content of a manifest block, after the grid header: the reference of
// the block before it (address `u64`, checksum `u128`; address 0 on the
// oldest), the entry count (`u32`), four zero bytes, the entries, zero to the
// end of the block.
const COUNT: usize = 24;
const ENTRIES: usize = 32;
const CONTENT_SIZE: usize = BLOCK_SIZE - HEADER_SIZE;
/// Bytes of a block's content that hold entries.
const SPACE: usize = CONTENT_SIZE - ENTRIES;
/// Bytes of an entry before its keys: change `u8`, level `u8`, tree `u32`,
/// key lengths `u16` and `u16`, timestamp min and max, size, header address
/// (`u64` each) and header checksum `u128`.
const ENTRY: usize = 58;
const ENTRY_SIZE_MAX: usize = ENTRY + 2 * KEY_SIZE_MAX;
/// Entries a block holds at least, but the last of a checkpoint's.
pub const ENTRIES_MIN: usize = SPACE / ENTRY_SIZE_MAX;
/// Bytes of a bucket's entry: change `u8` (3), table `u32`, bucket `u64`,
/// tree `u32`.
const BUCKET_ENTRY: usize = 17;
/// The first tree id of a time bucket; every other tree, a table's own
/// included, is below it.
pub const BUCKET_TREES: u32 = 1 << 31;

/// A time bucket of a segmented table and the tree that holds its rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Bucket {
    pub table: u32,
    /// The bucket's number, ordered as its time range (`segment::bucket`).
    pub bucket: u64,
    pub tree: u32,
}

impl Bucket {
    fn valid(&self) -> Result<(), String> {
        if self.table >= BUCKET_TREES || !(BUCKET_TREES..u32::MAX).contains(&self.tree) {
            return Err(format!(
                "bucket {} of table {} in tree {}",
                self.bucket, self.table, self.tree
            ));
        }
        Ok(())
    }
}

/// A part as the manifest knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Part {
    pub tree: u32,
    pub level: u8,
    /// The part's visible range: its smallest and largest key, or for a
    /// part installed clipped by a move, a narrower range whose rows alone
    /// it shows (document 01 section 4, Relocatable parts).
    pub key_min: Vec<u8>,
    pub key_max: Vec<u8>,
    pub timestamp_min: u64,
    pub timestamp_max: u64,
    /// Bytes of the part.
    pub size: u64,
    /// The part's header block.
    pub header: Reference,
}

/// What names a part in the log.
type Id = (u32, u8, u64, u128);

impl Part {
    fn id(&self) -> Id {
        (
            self.tree,
            self.level,
            self.header.address,
            self.header.checksum,
        )
    }

    /// The part's place in its level: newest first in level 0, by key below.
    fn slot(&self) -> Vec<u8> {
        if self.level > 0 {
            return self.key_min.clone();
        }
        let mut slot = (u64::MAX - self.timestamp_max).to_be_bytes().to_vec();
        slot.extend_from_slice(&self.header.address.to_be_bytes());
        slot.extend_from_slice(&self.header.checksum.to_be_bytes());
        slot
    }

    fn encoded_size(&self) -> usize {
        ENTRY + self.key_min.len() + self.key_max.len()
    }

    fn valid(&self) -> Result<(), String> {
        let problem = if self.level >= LEVELS {
            format!("level {} below {LEVELS}", self.level)
        } else if self.key_min.len() > KEY_SIZE_MAX || self.key_max.len() > KEY_SIZE_MAX {
            format!("keys of at most {KEY_SIZE_MAX} bytes")
        } else if self.key_min > self.key_max {
            "the key range is ordered".to_string()
        } else if self.timestamp_min > self.timestamp_max {
            "the timestamp range is ordered".to_string()
        } else if self.header.address == 0 {
            "the header is a block".to_string()
        } else {
            return Ok(());
        };
        Err(problem)
    }

    fn contains(&self, key: &[u8]) -> bool {
        self.key_min[..] <= *key && *key <= self.key_max[..]
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Change {
    Insert = 1,
    Remove = 2,
    /// A time bucket created; buckets are not removed yet (T7.2.5).
    Bucket = 3,
}

/// The manifest holds as many parts as it was built for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Full;

/// Every part of every tree of a shard, and the log that persists them.
pub struct Manifest {
    /// By (tree, level), the parts by [`Part::slot`].
    levels: BTreeMap<(u32, u8), BTreeMap<Vec<u8>, Part>>,
    len: usize,
    /// The most parts and buckets, together.
    parts_max: usize,
    /// The time buckets, by (table, bucket), and the tree the next one gets.
    buckets: Vec<Bucket>,
    next_tree: u32,
    /// Changes the log does not hold yet.
    pending: BTreeMap<Id, (Change, Part)>,
    pending_buckets: BTreeMap<(u32, u64), u32>,
    /// The log's blocks, oldest first, and the newest's reference.
    blocks: Vec<u64>,
    root: Reference,
    /// Bytes the entries of the live parts take, and of the changes.
    live_bytes: usize,
    pending_bytes: usize,
    /// The checkpoint in progress: whether blocks are left to encode, how
    /// many are encoded and written, and the most the log may then hold.
    /// Its entries are the changes in `writing`, or on a rewrite every live
    /// part after `cursor`, the last one encoded. A rewrite releases the old
    /// log's blocks in `retired` and drops the changes in `dropped`, in
    /// steps.
    encoding: bool,
    encoded: usize,
    written: usize,
    log_max: usize,
    writing: BTreeMap<Id, (Change, Part)>,
    writing_buckets: BTreeMap<(u32, u64), u32>,
    rewriting: bool,
    cursor: Option<((u32, u8), Vec<u8>)>,
    /// The buckets a rewrite has encoded.
    bucket_cursor: usize,
    retired: Vec<u64>,
    dropped: BTreeMap<Id, (Change, Part)>,
    dropped_buckets: BTreeMap<(u32, u64), u32>,
    /// Checkpoints started since the manifest was built.
    checkpoints: u64,
}

impl Manifest {
    /// An empty manifest of at most `parts_max` parts and buckets together.
    pub fn new(parts_max: usize) -> Manifest {
        Manifest {
            levels: BTreeMap::new(),
            len: 0,
            parts_max,
            buckets: Vec::new(),
            next_tree: BUCKET_TREES,
            pending: BTreeMap::new(),
            pending_buckets: BTreeMap::new(),
            blocks: Vec::new(),
            root: Reference::default(),
            live_bytes: 0,
            pending_bytes: 0,
            encoding: false,
            encoded: 0,
            written: 0,
            log_max: 0,
            writing: BTreeMap::new(),
            writing_buckets: BTreeMap::new(),
            rewriting: false,
            cursor: None,
            bucket_cursor: 0,
            retired: Vec::new(),
            dropped: BTreeMap::new(),
            dropped_buckets: BTreeMap::new(),
            checkpoints: 0,
        }
    }

    /// The parts.
    pub fn len(&self) -> usize {
        self.len
    }

    /// The parts and buckets the manifest has room for.
    pub fn free(&self) -> usize {
        self.parts_max - self.len - self.buckets.len()
    }

    /// Whether the manifest holds as many parts and buckets as it may.
    fn full(&self) -> bool {
        self.free() == 0
    }

    /// The tree of `bucket` of `table`, if the bucket exists.
    pub fn bucket(&self, table: u32, bucket: u64) -> Option<u32> {
        let at = (self.buckets).binary_search_by_key(&(table, bucket), |b| (b.table, b.bucket));
        at.ok().map(|i| self.buckets[i].tree)
    }

    /// Creates `bucket` of `table`, which must not exist, and returns its
    /// tree, the next id from [`BUCKET_TREES`] on; or returns [`Full`] and
    /// changes nothing when the manifest holds as many entries as it may.
    pub fn add_bucket(&mut self, table: u32, bucket: u64) -> Result<u32, Full> {
        self.unchanging();
        if self.full() || self.next_tree == u32::MAX {
            return Err(Full);
        }
        let tree = self.next_tree;
        if let Err(problem) = self.try_insert_bucket(Bucket {
            table,
            bucket,
            tree,
        }) {
            panic!("{problem}");
        }
        assert!(self.pending_buckets.insert((table, bucket), tree).is_none());
        self.pending_bytes += BUCKET_ENTRY;
        Ok(tree)
    }

    /// Inserts `b` in its place; an `Err` for one that exists, an invalid
    /// one, or one more than the manifest may hold.
    fn try_insert_bucket(&mut self, b: Bucket) -> Result<(), String> {
        b.valid()?;
        let found =
            (self.buckets).binary_search_by_key(&(b.table, b.bucket), |x| (x.table, x.bucket));
        let Err(at) = found else {
            return Err(format!("bucket {} of table {} twice", b.bucket, b.table));
        };
        if self.full() {
            return Err(format!("at most {} parts and buckets", self.parts_max));
        }
        // shortcut: an insertion moves the buckets after it, 16 bytes each,
        // 160 KiB at 10,000 buckets, once per bucket created; use a B-tree
        // if tables get hundreds of thousands of buckets.
        self.buckets.insert(at, b);
        self.live_bytes += BUCKET_ENTRY;
        // Ids increase with creation. A removal (T7.2.5) must keep the next
        // one a function of the live buckets, as a load computes it.
        self.next_tree = self.next_tree.max(b.tree + 1);
        Ok(())
    }

    /// The buckets of `table` within `range`, in order, and how many
    /// buckets the lookup compared: two binary searches, at most
    /// `2 * (ceil(log2(n + 1)) + 1)` for n buckets, whatever the range holds.
    pub fn buckets(&self, table: u32, range: RangeInclusive<u64>) -> (&[Bucket], u32) {
        let mut probes = 0;
        let mut until = |key: (u32, u64), inclusive: bool| {
            self.buckets.partition_point(|b| {
                probes += 1;
                (b.table, b.bucket) < key || (inclusive && (b.table, b.bucket) == key)
            })
        };
        let start = until((table, *range.start()), false);
        let end = until((table, *range.end()), true).max(start);
        (&self.buckets[start..end], probes)
    }

    /// Bytes the buckets take in memory: 16 each, and the array's spare
    /// room, at most as much again.
    pub fn buckets_memory(&self) -> usize {
        self.buckets.capacity() * size_of::<Bucket>()
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Every part, by tree, then level, then place in the level.
    pub fn parts(&self) -> impl Iterator<Item = &Part> {
        self.levels.values().flat_map(|level| level.values())
    }

    /// Checkpoints started since the manifest was built or loaded. A block
    /// released before one is reused only after it is durable, so a scan
    /// pinned before it reads blocks nothing else writes until it starts.
    pub fn checkpoints(&self) -> u64 {
        self.checkpoints
    }

    /// The log's blocks, oldest first.
    pub fn blocks(&self) -> &[u64] {
        &self.blocks
    }

    /// The newest block of the log, which the superblock keeps; address 0
    /// for an empty log.
    pub fn root(&self) -> Reference {
        self.root
    }

    /// The most blocks a checkpoint of this manifest takes: its changes,
    /// unless they would take the log past twice the blocks its parts can,
    /// which a rewrite takes instead (section 3, Compaction of the log).
    // shortcut: `FreeSet::growth` does not count these blocks, so past about
    // 60,000 parts they reach `GROW_BELOW` and a write may get no_space below
    // the grid's limit; count them in growth once the shard's parts_max is set.
    pub fn checkpoint_blocks_max(&self) -> u64 {
        2 * self.parts_max.div_ceil(ENTRIES_MIN) as u64
    }

    /// Reserves `count` blocks of `set` for parts this manifest will hold,
    /// leaving free the most blocks its next checkpoint takes, so that the
    /// checkpoint always finds room for its log; [`NoSpace`] and nothing
    /// reserved otherwise.
    pub fn reserve(&self, set: &mut FreeSet, count: u64) -> Result<Reservation, NoSpace> {
        if set.available() < count + self.checkpoint_blocks_max() {
            return Err(NoSpace);
        }
        set.reserve(count)
    }

    /// Adds `part`, which must not overlap a part of its level deeper than
    /// level 0, or returns [`Full`] and changes nothing.
    pub fn add(&mut self, part: Part) -> Result<(), Full> {
        self.unchanging();
        if self.full() {
            return Err(Full);
        }
        let id = part.id();
        let size = part.encoded_size();
        self.insert(part.clone());
        match self.pending.remove(&id) {
            Some((Change::Remove, _)) => self.pending_bytes -= size,
            None => {
                self.pending.insert(id, (Change::Insert, part));
                self.pending_bytes += size;
            }
            Some((Change::Insert | Change::Bucket, _)) => unreachable!("a part is added once"),
        }
        Ok(())
    }

    /// Removes `part`, which the manifest holds.
    pub fn remove(&mut self, part: &Part) {
        self.unchanging();
        let at = (part.tree, part.level);
        let level = self
            .levels
            .get_mut(&at)
            .expect("the part's level has parts");
        let old = level.remove(&part.slot()).expect("the part is held");
        assert_eq!(&old, part, "the part is held");
        if level.is_empty() {
            self.levels.remove(&at);
        }
        self.len -= 1;
        let size = part.encoded_size();
        self.live_bytes -= size;
        match self.pending.remove(&part.id()) {
            Some((Change::Insert, _)) => self.pending_bytes -= size,
            None => {
                self.pending.insert(part.id(), (Change::Remove, old));
                self.pending_bytes += size;
            }
            Some((Change::Remove | Change::Bucket, _)) => unreachable!("a part is removed once"),
        }
    }

    /// The manifest does not change until a checkpoint's last block is
    /// encoded: a rewrite encodes the live parts block by block, and a part
    /// removed meanwhile would have its blocks released into the free set
    /// this checkpoint encodes, while its log still names the part.
    fn unchanging(&self) {
        assert!(!self.encoding, "no change during a checkpoint");
    }

    fn insert(&mut self, part: Part) {
        if let Err(problem) = self.try_insert(part) {
            panic!("{problem}");
        }
    }

    /// [`Manifest::insert`], with what it refuses an `Err`, after which the
    /// manifest is of no further use.
    fn try_insert(&mut self, part: Part) -> Result<(), String> {
        part.valid()?;
        let level = self.levels.entry((part.tree, part.level)).or_default();
        if part.level > 0 {
            let key = &part.key_min[..];
            let below = level
                .range::<[u8], _>((Unbounded, Included(key)))
                .next_back();
            let above = level.range::<[u8], _>((Excluded(key), Unbounded)).next();
            if !(below.is_none_or(|(_, p)| p.key_max < part.key_min)
                && above.is_none_or(|(_, p)| part.key_max < p.key_min))
            {
                let (n, tree) = (part.level, part.tree);
                return Err(format!(
                    "a part overlaps another in level {n} of tree {tree}"
                ));
            }
        }
        if level.contains_key(&part.slot()) {
            return Err("a part is added once".to_string());
        }
        if self.len + self.buckets.len() == self.parts_max {
            return Err(format!("at most {} parts and buckets", self.parts_max));
        }
        self.live_bytes += part.encoded_size();
        level.insert(part.slot(), part);
        self.len += 1;
        Ok(())
    }

    /// Calls `found` with every part of `tree` whose range holds `key`,
    /// newest first, and returns how many parts it inspected: every part of
    /// level 0, and at most one of each level below.
    pub fn for_key(&self, tree: u32, key: &[u8], mut found: impl FnMut(&Part)) -> usize {
        let mut inspected = 0;
        for (&(_, level), parts) in self.levels.range((tree, 0)..(tree, LEVELS)) {
            if level == 0 {
                inspected += parts.len();
                parts
                    .values()
                    .filter(|p| p.contains(key))
                    .for_each(&mut found);
            } else if let Some((_, part)) = parts
                .range::<[u8], _>((Unbounded, Included(key)))
                .next_back()
            {
                inspected += 1;
                if part.contains(key) {
                    found(part);
                }
            }
        }
        inspected
    }

    /// Calls `found` with every part of `tree` that overlaps the keys from
    /// `min` to `max`, newest first, and in key order within a level.
    pub fn for_range(&self, tree: u32, min: &[u8], max: &[u8], mut found: impl FnMut(&Part)) {
        for level in 0..LEVELS {
            self.overlapping(tree, level, min, max).for_each(&mut found);
        }
    }

    /// The parts of `level` of `tree`, newest first in level 0, by key below.
    pub fn level(&self, tree: u32, level: u8) -> impl DoubleEndedIterator<Item = &Part> {
        self.levels
            .get(&(tree, level))
            .into_iter()
            .flat_map(BTreeMap::values)
    }

    /// The parts of `level` of `tree` that overlap the keys from `min` to
    /// `max`, in the order of [`Manifest::level`]; below level 0 it looks up
    /// only those.
    pub fn overlapping<'a>(
        &'a self,
        tree: u32,
        level: u8,
        min: &'a [u8],
        max: &'a [u8],
    ) -> impl Iterator<Item = &'a Part> {
        assert!(min <= max);
        let overlaps = move |p: &&Part| p.key_min[..] <= *max && *min <= p.key_max[..];
        let parts = self.levels.get(&(tree, level));
        let all = parts
            .filter(|_| level == 0)
            .into_iter()
            .flat_map(BTreeMap::values);
        let below = parts
            .filter(|_| level > 0)
            .into_iter()
            .flat_map(move |parts| {
                let first = parts
                    .range::<[u8], _>((Unbounded, Included(min)))
                    .next_back();
                first
                    .into_iter()
                    .chain(parts.range::<[u8], _>((Excluded(min), Included(max))))
                    .map(|(_, p)| p)
            });
        all.chain(below).filter(overlaps)
    }

    /// Starts a checkpoint of the changes since the last one, or of every
    /// live part if the log would grow past twice what they take at most,
    /// in which case the old log is released. It checks that `set` has room
    /// for the most blocks they can take and returns [`NoSpace`], changing
    /// nothing, when it has not. Then [`Manifest::tidy`] until it is done,
    /// and [`Manifest::encode`] and [`Manifest::written`] for each block
    /// until `encode` has none left; the next checkpoint starts after that.
    /// It costs the same whatever the manifest's size: block counts come
    /// from the parts and bytes counted as they change. Until the last
    /// block is encoded, a change fails an assertion; the free set is
    /// frozen after that, until the checkpoint is committed.
    pub fn checkpoint(&mut self, set: &mut FreeSet) -> Result<(), NoSpace> {
        assert!(
            !self.encoding
                && self.written == self.encoded
                && self.retired.is_empty()
                && self.dropped.is_empty()
                && self.dropped_buckets.is_empty(),
            "the last checkpoint is finished"
        );
        let changes = blocks_max(
            self.pending.len() + self.pending_buckets.len(),
            self.pending_bytes,
        );
        let live = blocks_max(self.len + self.buckets.len(), self.live_bytes);
        let rewrite = self.blocks.len() + changes > 2 * live;
        let count = if rewrite { live } else { changes };
        assert!(
            count as u64 <= self.checkpoint_blocks_max(),
            "a checkpoint takes no more blocks than reservations leave free"
        );
        if set.available() < count as u64 {
            return Err(NoSpace);
        }
        self.encoding = true;
        self.encoded = 0;
        self.written = 0;
        self.log_max = 2 * live;
        self.rewriting = rewrite;
        self.cursor = None;
        self.bucket_cursor = 0;
        if rewrite {
            std::mem::swap(&mut self.blocks, &mut self.retired);
            self.root = Reference::default();
            std::mem::swap(&mut self.pending, &mut self.dropped);
            std::mem::swap(&mut self.pending_buckets, &mut self.dropped_buckets);
        } else {
            assert!(
                self.writing.is_empty() && self.writing_buckets.is_empty(),
                "the last changes are encoded"
            );
            std::mem::swap(&mut self.writing, &mut self.pending);
            std::mem::swap(&mut self.writing_buckets, &mut self.pending_buckets);
        }
        self.pending_bytes = 0;
        self.checkpoints += 1;
        Ok(())
    }

    /// After a checkpoint started a rewrite: releases up to [`TIDY`] blocks
    /// of the old log in `set` and drops the changes the rewrite makes
    /// moot; `false` once nothing is left. Run it to the end before
    /// `set` starts its own checkpoint, which freezes it.
    pub fn tidy(&mut self, set: &mut FreeSet) -> bool {
        for _ in 0..TIDY {
            if let Some(address) = self.retired.pop() {
                set.release(address);
            } else if self.dropped.pop_first().is_none()
                && self.dropped_buckets.pop_first().is_none()
            {
                return false;
            }
        }
        true
    }

    /// The live parts after `cursor`, a part's (tree, level) and slot, in
    /// the order of [`Manifest::parts`].
    fn live_after<'a>(
        &'a self,
        cursor: Option<&'a ((u32, u8), Vec<u8>)>,
    ) -> impl Iterator<Item = &'a Part> + 'a {
        let (first, rest) = match cursor {
            None => (None, self.levels.range(..)),
            Some((at, slot)) => (
                self.levels.get(at).map(|level| {
                    level
                        .range::<[u8], _>((Excluded(&slot[..]), Unbounded))
                        .map(|(_, p)| p)
                }),
                self.levels.range((Excluded(*at), Unbounded)),
            ),
        };
        first
            .into_iter()
            .flatten()
            .chain(rest.flat_map(|(_, level)| level.values()))
    }

    /// Writes the next block of the checkpoint into `content`, the block
    /// after its grid header, takes its address from `set` and returns it;
    /// `None` once every entry is encoded. A block holds the entries that
    /// fill it, packed in order, so it costs no more than its own entries.
    pub fn encode(&mut self, set: &mut FreeSet, content: &mut [u8]) -> Option<u64> {
        assert!(self.encoding && content.len() == CONTENT_SIZE);
        assert_eq!(self.encoded, self.written, "the last block is written");
        let more = if self.rewriting {
            self.bucket_cursor < self.buckets.len()
                || self.live_after(self.cursor.as_ref()).next().is_some()
        } else {
            !self.writing_buckets.is_empty() || !self.writing.is_empty()
        };
        if !more {
            self.encoding = false;
            assert!(self.blocks.len() <= self.log_max, "the log is bounded");
            return None;
        }
        content[..8].copy_from_slice(&self.root.address.to_le_bytes());
        content[8..COUNT].copy_from_slice(&self.root.checksum.to_le_bytes());
        content[COUNT + 4..ENTRIES].fill(0);
        let entries = &mut content[ENTRIES..];
        let (mut used, mut count) = (0, 0u32);
        if self.rewriting {
            while let Some(&b) = self.buckets.get(self.bucket_cursor)
                && used + BUCKET_ENTRY <= SPACE
            {
                used = put_bucket(entries, used, b);
                count += 1;
                self.bucket_cursor += 1;
            }
            let mut last = None;
            for part in self.live_after(self.cursor.as_ref()) {
                if used + part.encoded_size() > SPACE {
                    break;
                }
                used = put(entries, used, Change::Insert, part);
                count += 1;
                last = Some(part);
            }
            if let Some(p) = last {
                self.cursor = Some(((p.tree, p.level), p.slot()));
            }
        } else {
            while let Some(entry) = self.writing_buckets.first_entry()
                && used + BUCKET_ENTRY <= SPACE
            {
                let (&(table, bucket), &tree) = (entry.key(), entry.get());
                used = put_bucket(
                    entries,
                    used,
                    Bucket {
                        table,
                        bucket,
                        tree,
                    },
                );
                count += 1;
                entry.remove();
            }
            while let Some(entry) = self.writing.first_entry() {
                let (change, part) = entry.get();
                if used + part.encoded_size() > SPACE {
                    break;
                }
                used = put(entries, used, *change, part);
                count += 1;
                entry.remove();
            }
        }
        assert!(count > 0, "a block holds an entry");
        entries[used..].fill(0);
        content[COUNT..COUNT + 4].copy_from_slice(&count.to_le_bytes());
        let address = set
            .acquire()
            .expect("the checkpoint found room for its blocks");
        self.blocks.push(address);
        self.encoded += 1;
        Some(address)
    }

    /// The block [`Manifest::encode`] returned was handed to the grid, which
    /// returned `reference`; it is the log's newest.
    pub fn written(&mut self, reference: Reference) {
        assert_eq!(self.written + 1, self.encoded, "a block is encoded");
        let address = *self.blocks.last().expect("a block");
        assert_eq!(reference.address, address, "the block encoded");
        self.root = reference;
        self.written += 1;
    }
}

/// Entries [`Manifest::tidy`] handles at most per step.
pub const TIDY: usize = 200;

/// The most blocks `entries` entries of `bytes` bytes take, packed in order
/// as [`Manifest::encode`] packs them: [`ENTRIES_MIN`] entries always fit a
/// block, and every block but the last is fuller than `SPACE` less the
/// largest entry, or the next entry would have fit.
fn blocks_max(entries: usize, bytes: usize) -> usize {
    let by_bytes = match bytes {
        0 => 0,
        _ => (bytes - 1) / (SPACE - ENTRY_SIZE_MAX + 1) + 1,
    };
    entries.div_ceil(ENTRIES_MIN).min(by_bytes)
}

/// Writes the entry of `change` to `part` at `at` of `entries`, and
/// returns its end.
fn put(entries: &mut [u8], at: usize, change: Change, part: &Part) -> usize {
    let lengths =
        [part.key_min.len(), part.key_max.len()].map(|n| u16::try_from(n).expect("a key length"));
    let mut end = at;
    let mut push = |bytes: &[u8]| {
        entries[end..end + bytes.len()].copy_from_slice(bytes);
        end += bytes.len();
    };
    push(&[change as u8, part.level]);
    push(&part.tree.to_le_bytes());
    push(&lengths[0].to_le_bytes());
    push(&lengths[1].to_le_bytes());
    for value in [
        part.timestamp_min,
        part.timestamp_max,
        part.size,
        part.header.address,
    ] {
        push(&value.to_le_bytes());
    }
    push(&part.header.checksum.to_le_bytes());
    push(&part.key_min);
    push(&part.key_max);
    assert_eq!(end - at, part.encoded_size());
    end
}

/// Writes the entry of bucket `b` at `at` of `entries`, and returns its end.
fn put_bucket(entries: &mut [u8], at: usize, b: Bucket) -> usize {
    let e = &mut entries[at..at + BUCKET_ENTRY];
    e[0] = Change::Bucket as u8;
    e[1..5].copy_from_slice(&b.table.to_le_bytes());
    e[5..13].copy_from_slice(&b.bucket.to_le_bytes());
    e[13..].copy_from_slice(&b.tree.to_le_bytes());
    at + BUCKET_ENTRY
}

/// Decodes the bucket entry at `at` of `entries`, and returns it with its end.
fn bucket_entry(entries: &[u8], at: usize) -> Result<(Bucket, usize), String> {
    let e = (entries.get(at..at + BUCKET_ENTRY))
        .ok_or_else(|| format!("the entry at byte {at} runs past the block"))?;
    let u32_at = |i: usize| u32::from_le_bytes(e[i..i + 4].try_into().expect("4 bytes"));
    let b = Bucket {
        table: u32_at(1),
        bucket: u64_at(e, 5),
        tree: u32_at(13),
    };
    b.valid()?;
    Ok((b, at + BUCKET_ENTRY))
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("8 bytes"))
}

fn u128_at(bytes: &[u8], at: usize) -> u128 {
    u128::from_le_bytes(bytes[at..at + 16].try_into().expect("16 bytes"))
}

fn u16_at(bytes: &[u8], at: usize) -> usize {
    usize::from(u16::from_le_bytes(
        bytes[at..at + 2].try_into().expect("2 bytes"),
    ))
}

/// Decodes the entry at `at` of `entries`, and returns it with its end.
fn entry(entries: &[u8], at: usize) -> Result<(Change, Part, usize), String> {
    let past = || format!("the entry at byte {at} runs past the block");
    let e = entries.get(at..at + ENTRY).ok_or_else(past)?;
    let change = match e[0] {
        1 => Change::Insert,
        2 => Change::Remove,
        other => return Err(format!("manifest entry of change {other}")),
    };
    let (min, max) = (u16_at(e, 6), u16_at(e, 8));
    let keys = at + ENTRY;
    if keys + min + max > entries.len() {
        return Err(past());
    }
    let part = Part {
        tree: u32::from_le_bytes(e[2..6].try_into().expect("4 bytes")),
        level: e[1],
        key_min: entries[keys..keys + min].to_vec(),
        key_max: entries[keys + min..keys + min + max].to_vec(),
        timestamp_min: u64_at(e, 10),
        timestamp_max: u64_at(e, 18),
        size: u64_at(e, 26),
        header: Reference {
            address: u64_at(e, 34),
            checksum: u128_at(e, 42),
        },
    };
    part.valid()?;
    Ok((change, part, keys + min + max))
}

/// Reads a manifest back from its log, newest block first. Read each block
/// [`Loader::next`] names through the grid and hand its content to
/// [`Loader::decode`]; [`Loader::finish`] yields the manifest once the
/// oldest is decoded. A block that fails its read is repaired by its
/// reference and read again; nothing of the log is applied before then.
pub struct Loader {
    next: Reference,
    root: Reference,
    /// The blocks read, newest first.
    blocks: Vec<u64>,
    /// Every part the blocks read name, live or removed by its newest entry.
    seen: BTreeMap<Id, Option<Part>>,
    /// Every bucket they name, and its tree.
    buckets: BTreeMap<(u32, u64), u32>,
}

impl Loader {
    /// Reads the log whose newest block is `root`, from the superblock.
    pub fn new(root: Reference) -> Loader {
        Loader {
            next: root,
            root,
            blocks: Vec::new(),
            seen: BTreeMap::new(),
            buckets: BTreeMap::new(),
        }
    }

    /// The block to read next; `None` once the whole log is read.
    pub fn next(&self) -> Option<Reference> {
        (self.next.address != 0).then_some(self.next)
    }

    /// Decodes `content`, the block [`Loader::next`] named, after its grid
    /// header, as the grid verified it.
    pub fn decode(&mut self, content: &[u8]) {
        if let Err(problem) = self.try_decode(content) {
            panic!("{problem}");
        }
    }

    /// [`Loader::decode`], with a malformed block an `Err`, not a panic, for
    /// a reader that trusts a file no further than its checksums; after an
    /// `Err` the loader is of no further use.
    pub fn try_decode(&mut self, content: &[u8]) -> Result<(), String> {
        assert!(self.next.address != 0 && content.len() == CONTENT_SIZE);
        let count = u32::from_le_bytes(content[COUNT..COUNT + 4].try_into().expect("4 bytes"));
        if !crate::part::zero(&content[COUNT + 4..ENTRIES]) {
            return Err("zero after the count".to_string());
        }
        let entries = &content[ENTRIES..];
        let mut at = 0;
        for _ in 0..count {
            if entries.get(at) == Some(&(Change::Bucket as u8)) {
                let (b, end) = bucket_entry(entries, at)?;
                at = end;
                let tree = *self.buckets.entry((b.table, b.bucket)).or_insert(b.tree);
                if tree != b.tree {
                    let (n, table) = (b.bucket, b.table);
                    return Err(format!("bucket {n} of table {table} in two trees"));
                }
                continue;
            }
            let (change, part, end) = entry(entries, at)?;
            at = end;
            // The newest entry of a part decides; the blocks come newest first.
            self.seen
                .entry(part.id())
                .or_insert((change == Change::Insert).then_some(part));
        }
        if !crate::part::zero(&entries[at..]) {
            return Err("zero after the entries".to_string());
        }
        self.blocks.push(self.next.address);
        self.next = Reference {
            address: u64_at(content, 0),
            checksum: u128_at(content, 8),
        };
        Ok(())
    }

    /// The manifest of at most `parts_max` parts the log holds, which must be
    /// read to its oldest block.
    pub fn finish(self, parts_max: usize) -> Manifest {
        self.try_finish(parts_max)
            .unwrap_or_else(|problem| panic!("{problem}"))
    }

    /// [`Loader::finish`], with parts that cannot be held together, such as
    /// two that overlap in a level below 0, an `Err`, not a panic.
    pub fn try_finish(self, parts_max: usize) -> Result<Manifest, String> {
        assert!(self.next().is_none(), "the whole log is read");
        let mut manifest = Manifest::new(parts_max);
        let mut trees = BTreeSet::new();
        for ((table, bucket), tree) in self.buckets {
            if !trees.insert(tree) {
                return Err(format!("tree {tree} holds two buckets"));
            }
            manifest.try_insert_bucket(Bucket {
                table,
                bucket,
                tree,
            })?;
        }
        for part in self.seen.into_values().flatten() {
            manifest.try_insert(part)?;
        }
        manifest.blocks = self.blocks;
        manifest.blocks.reverse();
        manifest.root = self.root;
        Ok(manifest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use granite_io::memory::SplitMix64;
    use granite_storage::growth::GridSize;

    const STEP: u64 = FORMAT.grid_growth_step;

    fn part(tree: u32, level: u8, min: u64, max: u64, header: u64) -> Part {
        Part {
            tree,
            level,
            key_min: min.to_be_bytes().to_vec(),
            key_max: max.to_be_bytes().to_vec(),
            timestamp_min: header,
            timestamp_max: header,
            size: 1,
            header: Reference {
                address: header,
                checksum: u128::from(header) << 64,
            },
        }
    }

    fn free_set() -> FreeSet {
        FreeSet::new(GridSize::new(STEP, STEP))
    }

    /// Runs a whole checkpoint of `manifest` and `set`, with a reference
    /// whose checksum is the content's first bytes (none is verified here),
    /// and returns the blocks written: address and content.
    fn checkpoint(manifest: &mut Manifest, set: &mut FreeSet) -> Vec<(u64, Vec<u8>)> {
        manifest.checkpoint(set).expect("room");
        while manifest.tidy(set) {}
        let mut out = Vec::new();
        let mut content = vec![0xa5; CONTENT_SIZE];
        while let Some(address) = manifest.encode(set, &mut content) {
            manifest.written(Reference {
                address,
                checksum: u128_at(&content, ENTRIES) ^ u128::from(address),
            });
            out.push((address, content.clone()));
        }
        set.checkpoint();
        set.checkpoint_durable();
        out
    }

    /// At the grid's limit a reservation leaves free the most blocks the
    /// next checkpoint takes: the one that would take them is refused, and
    /// the checkpoint after the largest one allowed finds room for its log.
    #[test]
    fn a_reservation_leaves_room_for_the_next_checkpoint() {
        let (mut manifest, mut set) = (Manifest::new(2 * ENTRIES_MIN), free_set());
        let held = manifest.checkpoint_blocks_max();
        assert_eq!(held, 4);
        for header in 1..=2 * ENTRIES_MIN as u64 {
            let mut p = part(0, 0, 1, 2, header);
            p.key_min = vec![0; KEY_SIZE_MAX];
            p.key_max = vec![0xff; KEY_SIZE_MAX];
            manifest.add(p).unwrap();
        }
        // Other data takes the grid but for 10 blocks and the held ones.
        while set.available() > held + 10 {
            set.acquire().unwrap();
        }
        assert!(manifest.reserve(&mut set, 11).is_err());
        let mut flush = manifest.reserve(&mut set, 10).unwrap();
        while flush.left() > 0 {
            set.acquire_reserved(&mut flush);
        }
        set.forfeit(flush);
        assert_eq!(set.available(), held);
        assert_eq!(checkpoint(&mut manifest, &mut set).len(), 2);
    }

    #[test]
    #[should_panic(expected = "a part overlaps another in level 1")]
    fn an_overlap_below_level_0_is_rejected() {
        let mut manifest = Manifest::new(8);
        manifest.add(part(0, 1, 10, 20, 1)).unwrap();
        manifest.add(part(0, 1, 30, 40, 2)).unwrap();
        manifest.add(part(0, 1, 20, 25, 3)).unwrap();
    }

    /// A log block whose checksum would hold but whose entries are wrong is
    /// an `Err` from the loader, not a panic: an unknown change, or parts
    /// that overlap below level 0.
    #[test]
    fn a_malformed_log_is_an_error() {
        let (mut manifest, mut set) = (Manifest::new(8), free_set());
        manifest.add(part(0, 1, 10, 20, 1)).unwrap();
        manifest.add(part(0, 1, 30, 40, 2)).unwrap();
        let blocks = checkpoint(&mut manifest, &mut set);
        let [(address, content)] = &blocks[..] else {
            panic!("one block")
        };
        let root = Reference {
            address: *address,
            checksum: 0,
        };
        let mut overlapping = content.clone();
        let at = overlapping
            .windows(8)
            .position(|w| w == 30u64.to_be_bytes())
            .expect("the second part's smallest key");
        overlapping[at..at + 8].copy_from_slice(&15u64.to_be_bytes());
        let mut loader = Loader::new(root);
        assert_eq!(loader.try_decode(&overlapping), Ok(()));
        assert_eq!(
            loader.try_finish(8).err().as_deref(),
            Some("a part overlaps another in level 1 of tree 0")
        );
        let mut unknown = content.clone();
        unknown[ENTRIES] = 9;
        assert_eq!(
            Loader::new(root).try_decode(&unknown),
            Err("manifest entry of change 9".to_string())
        );
    }

    /// A change during a checkpoint that appends to the log: its blocks
    /// would be released into the free set this checkpoint encodes.
    #[test]
    #[should_panic(expected = "no change during a checkpoint")]
    fn a_change_during_a_checkpoint_fails_an_assertion() {
        let (mut manifest, mut set) = (Manifest::new(8), free_set());
        manifest.add(part(0, 0, 1, 2, 1)).unwrap();
        manifest.checkpoint(&mut set).unwrap();
        manifest.add(part(0, 0, 1, 2, 2)).unwrap();
    }

    #[test]
    #[should_panic(expected = "no change during a checkpoint")]
    fn a_change_during_a_rewrite_of_the_log_fails_an_assertion() {
        let (mut manifest, mut set) = (Manifest::new(8), free_set());
        for header in 1..=2 {
            manifest.add(part(0, 0, 1, 2, header)).unwrap();
            checkpoint(&mut manifest, &mut set);
        }
        // The log's 2 blocks and 1 of changes pass twice the 1 block live.
        manifest.add(part(0, 0, 1, 2, 3)).unwrap();
        manifest.checkpoint(&mut set).unwrap();
        manifest.add(part(0, 0, 1, 2, 4)).unwrap();
    }

    #[test]
    #[should_panic(expected = "a part overlaps another in level 6")]
    fn a_part_inside_another_below_level_0_is_rejected() {
        let mut manifest = Manifest::new(8);
        manifest.add(part(0, 6, 10, 40, 1)).unwrap();
        manifest.add(part(0, 6, 20, 30, 2)).unwrap();
    }

    #[test]
    fn level_0_and_other_trees_may_overlap() {
        let mut manifest = Manifest::new(8);
        manifest.add(part(0, 0, 10, 40, 1)).unwrap();
        manifest.add(part(0, 0, 20, 30, 2)).unwrap();
        manifest.add(part(0, 1, 10, 40, 3)).unwrap();
        manifest.add(part(1, 1, 10, 40, 4)).unwrap();
        manifest.add(part(0, 2, 10, 40, 5)).unwrap();
        manifest.add(part(0, 1, 41, 50, 6)).unwrap();
        let mut found = Vec::new();
        manifest.for_key(0, &25u64.to_be_bytes(), |p| found.push(p.header.address));
        assert_eq!(found, [2, 1, 3, 5], "newest first");
    }

    #[test]
    fn a_full_manifest_refuses_a_part() {
        let mut manifest = Manifest::new(2);
        manifest.add(part(0, 0, 1, 2, 1)).unwrap();
        manifest.add(part(0, 0, 1, 2, 2)).unwrap();
        assert_eq!(manifest.add(part(0, 0, 1, 2, 3)), Err(Full));
        assert_eq!(manifest.len(), 2);
        manifest.remove(&part(0, 0, 1, 2, 1));
        manifest.add(part(0, 0, 1, 2, 3)).unwrap();
    }

    /// 10,000 parts of one tree across 7 levels, each deeper level holding
    /// more: a lookup inspects every part of level 0 and at most one in each
    /// level below, and finds what a scan of every part finds. Smaller under
    /// Miri, as the sizes below say.
    #[test]
    fn a_key_lookup_inspects_one_part_per_level_below_0() {
        let seed = 0x1007_c0de;
        let mut random = SplitMix64(seed);
        // Under Miri, which runs some 1,000 times slower, 100 parts and 50
        // lookups; natively the gate's 10,000 parts and 10,000 lookups.
        let (counts, lookups) = if cfg!(miri) {
            ([4, 4, 6, 10, 16, 24, 36], 50)
        } else {
            ([4, 12, 60, 180, 600, 1_800, 7_344], 10_000)
        };
        let parts: u64 = counts.iter().sum();
        let mut manifest = Manifest::new(parts as usize);
        let mut header = 0;
        for (level, &count) in counts.iter().enumerate() {
            let width = u64::MAX / count;
            for i in 0..count {
                header += 1;
                let (min, max) = if level == 0 {
                    let [a, b] = [random.next_u64(), random.next_u64()];
                    (a.min(b), a.max(b))
                } else {
                    // Disjoint ranges with gaps, so some keys hit no part.
                    let start = i * width + random.next_u64() % (width / 4);
                    (start, start + width / 2)
                };
                manifest
                    .add(part(0, level as u8, min, max, header))
                    .unwrap();
            }
        }
        assert_eq!(manifest.len() as u64, parts);
        let mut most = 0;
        for _ in 0..lookups {
            let key = random.next_u64().to_be_bytes();
            let mut found = Vec::new();
            let inspected = manifest.for_key(0, &key, |p| found.push(p.clone()));
            assert!(
                inspected <= counts[0] as usize + 6,
                "{inspected} parts inspected"
            );
            most = most.max(inspected);
            let mut expected: Vec<&Part> = manifest.parts().filter(|p| p.contains(&key)).collect();
            expected.sort_by_key(|p| (p.level, u64::MAX - p.timestamp_max));
            assert_eq!(found.iter().collect::<Vec<_>>(), expected);
        }
        println!(
            "seed {seed:#x}: at most {most} parts inspected, {} in level 0",
            counts[0]
        );
    }

    /// Changes for the log tests: a random walk of the live parts between
    /// none and `high`, with keys of every length up to the largest.
    struct Churn {
        random: SplitMix64,
        live: Vec<Part>,
        header: u64,
        high: usize,
    }

    impl Churn {
        /// The next change: a part to add, or one of the live parts to remove.
        fn next(&mut self) -> (bool, Part) {
            let grow =
                self.random.next_u64() % (2 * self.high as u64 + 1) >= self.live.len() as u64;
            if grow || self.live.is_empty() {
                self.header += 1;
                let len = 8 + (self.random.next_u64() % (KEY_SIZE_MAX as u64 - 7)) as usize;
                let mut p = part(self.random.next_u64() as u32 % 4, 0, 0, 0, self.header);
                p.key_min.resize(len, 0);
                p.key_max = vec![0xff; len];
                p.timestamp_max = self.random.next_u64();
                p.timestamp_min = p.timestamp_max / 2;
                self.live.push(p.clone());
                (true, p)
            } else {
                let at = (self.random.next_u64() % self.live.len() as u64) as usize;
                (false, self.live.swap_remove(at))
            }
        }
    }

    fn apply(manifest: &mut Manifest, (add, part): &(bool, Part)) {
        if *add {
            manifest.add(part.clone()).unwrap();
        } else {
            manifest.remove(part);
        }
    }

    /// Two manifests, each with its own free set, given the same changes
    /// write the same blocks, byte for byte, at the same addresses.
    /// Smaller under Miri, as the sizes below say.
    #[test]
    fn the_same_changes_give_identical_blocks() {
        // Under Miri a tenth of the rounds, changes and parts.
        let (rounds, changes, high) = if cfg!(miri) {
            (20, 30, 40)
        } else {
            (200, 300, 400)
        };
        let mut churn = Churn {
            random: SplitMix64(0x1de7_1ca1),
            live: Vec::new(),
            header: 0,
            high,
        };
        let [mut a, mut b] = [Manifest::new(1_000), Manifest::new(1_000)];
        let [mut sa, mut sb] = [free_set(), free_set()];
        let mut blocks = 0;
        for round in 0..rounds {
            for _ in 0..churn.random.next_u64() % changes {
                let change = churn.next();
                apply(&mut a, &change);
                apply(&mut b, &change);
            }
            let (x, y) = (checkpoint(&mut a, &mut sa), checkpoint(&mut b, &mut sb));
            assert!(x == y, "round {round}: the blocks differ");
            blocks += x.len();
        }
        assert!(
            blocks > rounds / 2,
            "{blocks} blocks written in {rounds} rounds"
        );
    }

    /// Over 1,000,000 changes, with a checkpoint every 1,000, the log holds
    /// at most `2 * ceil(parts / ENTRIES_MIN)` blocks after every checkpoint.
    /// Smaller under Miri, as the sizes below say.
    #[test]
    fn the_log_stays_under_its_bound_over_1_000_000_changes() {
        let mut churn = Churn {
            random: SplitMix64(0xb0_0d1e),
            live: Vec::new(),
            header: 0,
            high: 3_000,
        };
        // Under Miri 1,000 changes, a checkpoint every 20, up to 300 parts:
        // still logs of several blocks, compacted many times.
        let (changes, every, phase, highs) = if cfg!(miri) {
            (1_000, 20, 125, [150, 3, 300, 0])
        } else {
            (1_000_000, 1_000, 125_000, [3_000, 50, 6_000, 0])
        };
        let mut manifest = Manifest::new(10_000);
        let mut set = free_set();
        let (mut most, mut rewrites, mut previous, mut longest) = (0.0f64, 0, 0, 0);
        for change in 1..=changes {
            // Phases of growth and shrinkage between none and the highest.
            churn.high = highs[(change / phase % 4) as usize];
            apply(&mut manifest, &churn.next());
            if change % every == 0 {
                checkpoint(&mut manifest, &mut set);
                let blocks = manifest.blocks().len();
                let bound = 2 * manifest.len().div_ceil(ENTRIES_MIN);
                assert!(
                    blocks <= bound,
                    "change {change}: {blocks} blocks, bound {bound}"
                );
                if bound > 0 {
                    most = most.max(blocks as f64 / bound as f64);
                }
                rewrites += usize::from(blocks < previous);
                previous = blocks;
                longest = longest.max(blocks);
            }
        }
        assert!(rewrites > 10, "the log was compacted {rewrites} times");
        assert!(longest > 1, "logs of up to {longest} blocks");
        assert_eq!(
            (ENTRIES_MIN, KEY_SIZE_MAX),
            (117, 528),
            "as document 01 states"
        );
        println!(
            "{changes} changes, {ENTRIES_MIN} entries per block at least; log at most \
             {most:.2} of its bound and {longest} blocks, compacted {rewrites} times"
        );
    }

    /// Loads the manifest whose log ends at `root` from `blocks`.
    fn load(blocks: &BTreeMap<u64, Vec<u8>>, root: Reference, parts_max: usize) -> Manifest {
        let mut loader = Loader::new(root);
        while let Some(reference) = loader.next() {
            loader.decode(&blocks[&reference.address]);
        }
        loader.finish(parts_max)
    }

    fn all_buckets(manifest: &Manifest) -> Vec<Bucket> {
        manifest.buckets.clone()
    }

    /// Buckets created between checkpoints, among parts that come and go,
    /// read back from the log after every checkpoint, appended or
    /// rewritten, with their trees; the next bucket of a loaded manifest
    /// gets the tree it would have got.
    #[test]
    fn buckets_survive_the_log_and_its_rewrites() {
        let rounds = if cfg!(miri) { 6 } else { 60 };
        let mut churn = Churn {
            random: SplitMix64(0xb0c),
            live: Vec::new(),
            header: 0,
            high: 50,
        };
        let (mut manifest, mut set) = (Manifest::new(1_000), free_set());
        let mut blocks = BTreeMap::new();
        let (mut created, mut rewrites, mut previous) = (0, 0, 0);
        for round in 0..rounds {
            for _ in 0..churn.random.next_u64() % 20 {
                apply(&mut manifest, &churn.next());
                if churn.random.next_u64().is_multiple_of(3) {
                    let (table, bucket) = (round % 3, churn.random.next_u64() % 1_000);
                    if manifest.bucket(table, bucket).is_none() {
                        let tree = manifest.add_bucket(table, bucket).unwrap();
                        assert_eq!(tree, BUCKET_TREES + created);
                        created += 1;
                    }
                }
            }
            blocks.extend(checkpoint(&mut manifest, &mut set));
            rewrites += usize::from(manifest.blocks().len() < previous);
            previous = manifest.blocks().len();
            let mut loaded = load(&blocks, manifest.root(), 1_000);
            assert!(loaded.parts().eq(manifest.parts()), "round {round}");
            assert_eq!(
                all_buckets(&loaded),
                all_buckets(&manifest),
                "round {round}"
            );
            for table in 0..3 {
                let range = 0..=u64::MAX;
                assert_eq!(
                    loaded.buckets(table, range.clone()).0,
                    manifest.buckets(table, range).0
                );
            }
            let next = (
                manifest.add_bucket(9, round.into()),
                loaded.add_bucket(9, round.into()),
            );
            assert_eq!(next.0, next.1);
            created += 1;
        }
        assert!(
            created > 10 && rewrites > 0,
            "{created} buckets, {rewrites} rewrites"
        );
    }

    /// Gate 5 of T6.1.5: 10,000 buckets of one table, created in random
    /// order, each with a part in its tree. Memory: the buckets take 16
    /// bytes each, at most twice that with the array's spare room. Lookups:
    /// a bucket's tree, and the buckets of any range, compare at most
    /// `2 * (ceil(log2(n + 1)) + 1)` buckets, 30 here, whatever the range holds,
    /// and a key lookup in a bucket's tree inspects that tree's parts alone.
    /// The log holds them in at most `2 * ceil(entries / 117)` blocks and
    /// reads back whole. Under Miri 100 buckets.
    #[test]
    fn the_manifest_handles_10_000_buckets_of_one_table() {
        let count: u64 = if cfg!(miri) { 100 } else { 10_000 };
        let mut random = SplitMix64(0xb0c7);
        let mut order: Vec<u64> = (0..count).map(|b| b * 3).collect();
        for i in (1..order.len()).rev() {
            order.swap(i, (random.next_u64() % (i as u64 + 1)) as usize);
        }
        let mut manifest = Manifest::new(3 * count as usize);
        // Another table's buckets, before and after it.
        for (table, bucket) in [(0, 5), (2, 0)] {
            manifest.add_bucket(table, bucket).unwrap();
        }
        let mut trees = BTreeMap::new();
        for (header, &bucket) in (1..).zip(&order) {
            let tree = manifest.add_bucket(1, bucket).unwrap();
            manifest.add(part(tree, 1, 0, 100, header)).unwrap();
            trees.insert(bucket, tree);
        }
        let n = count as usize + 2;
        assert_eq!(size_of::<Bucket>(), 16);
        let memory = manifest.buckets_memory();
        assert!(memory <= 2 * 16 * n, "{memory} bytes for {n} buckets");
        let bound = 2 * ((n + 1).next_power_of_two().trailing_zeros() + 1);
        let mut most = 0;
        for _ in 0..if cfg!(miri) { 100 } else { 10_000 } {
            let bucket = random.next_u64() % (3 * count + 3);
            assert_eq!(manifest.bucket(1, bucket), trees.get(&bucket).copied());
            let [a, b] = [0, 1].map(|_| random.next_u64() % (3 * count + 3));
            let range = a.min(b)..=a.max(b);
            let (found, probes) = manifest.buckets(1, range.clone());
            let want: Vec<(u64, u32)> = trees.range(range).map(|(&b, &t)| (b, t)).collect();
            let got: Vec<(u64, u32)> = found.iter().map(|b| (b.bucket, b.tree)).collect();
            assert_eq!(got, want);
            assert!(probes <= bound, "{probes} buckets compared, bound {bound}");
            most = most.max(probes);
            if let Some(&tree) = trees.get(&bucket) {
                let mut found = 0;
                let inspected = manifest.for_key(tree, &50u64.to_be_bytes(), |_| found += 1);
                assert_eq!((inspected, found), (1, 1));
            }
        }
        let (mut set, mut blocks) = (free_set(), BTreeMap::new());
        blocks.extend(checkpoint(&mut manifest, &mut set));
        let entries = 2 * count as usize + 2;
        assert!(manifest.blocks().len() <= 2 * entries.div_ceil(ENTRIES_MIN));
        let loaded = load(&blocks, manifest.root(), 3 * count as usize);
        assert_eq!(all_buckets(&loaded), all_buckets(&manifest));
        assert!(loaded.parts().eq(manifest.parts()));
        println!(
            "{n} buckets in {memory} bytes, at most {most} compared per range lookup \
             (bound {bound}), the log {} blocks",
            manifest.blocks().len()
        );
    }

    /// A bucket counts towards the manifest's limit as a part does.
    #[test]
    fn a_full_manifest_refuses_a_bucket() {
        let mut manifest = Manifest::new(2);
        manifest.add(part(0, 0, 1, 2, 1)).unwrap();
        assert_eq!(manifest.add_bucket(0, 1), Ok(BUCKET_TREES));
        assert_eq!(manifest.add_bucket(0, 2), Err(Full));
        assert_eq!(manifest.add(part(0, 0, 1, 2, 2)), Err(Full));
        assert_eq!(manifest.bucket(0, 2), None);
    }

    /// A bucket entry that is not one, two trees for one bucket, or one
    /// tree for two, is an `Err` from the loader.
    #[test]
    fn a_malformed_bucket_entry_is_an_error() {
        let (mut manifest, mut set) = (Manifest::new(8), free_set());
        manifest.add_bucket(1, 7).unwrap();
        manifest.add_bucket(1, 8).unwrap();
        let blocks = checkpoint(&mut manifest, &mut set);
        let [(address, content)] = &blocks[..] else {
            panic!("one block")
        };
        let root = Reference {
            address: *address,
            checksum: 0,
        };
        let decode = |change: &dyn Fn(&mut Vec<u8>)| {
            let mut bad = content.clone();
            change(&mut bad);
            let mut loader = Loader::new(root);
            loader.try_decode(&bad)?;
            loader.try_finish(8).map(|_| ())
        };
        assert_eq!(decode(&|_| {}), Ok(()));
        // The first entry's tree, then the second's.
        let tree = |i: usize| ENTRIES + i * BUCKET_ENTRY + 13;
        let below = |b: &mut Vec<u8>| b[tree(0)..tree(0) + 4].copy_from_slice(&5u32.to_le_bytes());
        assert_eq!(
            decode(&below),
            Err("bucket 7 of table 1 in tree 5".to_string())
        );
        let same = |b: &mut Vec<u8>| {
            let first = b[tree(0)..tree(0) + 4].to_vec();
            b[tree(1)..tree(1) + 4].copy_from_slice(&first);
        };
        assert_eq!(
            decode(&same),
            Err(format!("tree {BUCKET_TREES} holds two buckets"))
        );
        let twice = |b: &mut Vec<u8>| {
            b[ENTRIES + BUCKET_ENTRY + 5] = 7;
            b[tree(1)] += 1;
        };
        assert_eq!(
            decode(&twice),
            Err("bucket 7 of table 1 in two trees".to_string())
        );
    }
}
