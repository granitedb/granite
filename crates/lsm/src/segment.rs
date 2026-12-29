//! Time segments (document 01 section 5): a table that declares a time
//! bucket keeps one tree per bucket, so a scan of a time range opens only
//! the trees of the buckets it meets, however far each tree is compacted.
//!
//! A row's bucket is `floor(t / w)` for the value `t` of its time column and
//! the width `w`, both in the column's units ([`bucket`]): a function of the
//! value and the schema alone, so every replica puts a row in the same
//! bucket. The manifest gives each bucket its tree the first time a row is
//! written to it (`Manifest::add_bucket`), at that op.
//!
//! Only [`Segments`]' pool of trees takes writes, one per open bucket, each
//! with its memtables. A write to a bucket that is not open opens it in a
//! pool tree that is not in use, under the bucket's tree id, so a late row
//! for an old bucket joins that bucket's parts. After each half interval's
//! beat and compactions, [`Segments::compact`] releases every open tree that
//! has nothing in flight (`Tree::idle`): a bucket nobody writes goes idle
//! within about three intervals, once its flush and its compactions are
//! done, and a tree whose levels are over their targets stays open until
//! they are not. Flushes stay at the beats: a tree is never released early
//! by flushing it out of turn, which would break the pacing of document 01
//! section 3. A write is refused with [`Refused::Busy`], changing nothing,
//! only when every tree of the pool is busy at that op: more than
//! `time_buckets_open_max` buckets written within about three intervals.
//!
//! The schema requires the time column in the primary key (document 03
//! section 1.1, `TimeBucketKey`), so a key determines its bucket: a
//! uniqueness check reads one bucket's tree, and no key is in two buckets.
//! [`SegmentScan`] reads the buckets of its time range in ascending order,
//! each in key order, which within one partition is key order: the time
//! column follows the partition key.

use std::collections::BTreeMap;
use std::ops::{Bound, RangeInclusive};

use granite_columnar::part::Schema;
use granite_storage::free_set::FreeSet;
use granite_storage::growth::NoSpace;

use crate::manifest::{BUCKET_TREES, Full, Manifest};
use crate::memtable;
use crate::scan::{Expired, Scan, Step};
use crate::tree::{self, Tree};

/// The id of a pool tree that holds no bucket.
const CLOSED: u32 = u32::MAX;

/// The bucket of time `time` for buckets `width` units wide, both in the
/// time column's units: `floor(time / width)`, its sign bit flipped so that
/// the buckets sort as their times do.
pub fn bucket(time: i64, width: u64) -> u64 {
    let width = i64::try_from(width).expect("a width of at most i64::MAX");
    assert!(width > 0, "a width of at least 1");
    (time.div_euclid(width) as u64) ^ 1 << 63
}

/// Why a write was refused; it changed nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The bucket's memtable has no room ([`memtable::Full`]).
    Full,
    /// The bucket is not open and every tree of the pool is busy.
    Busy,
    /// The bucket is new and the manifest has no room for it and a part of
    /// every tree of the pool, which the next beat may flush.
    ManifestFull,
}

/// The trees of one segmented table: a pool, each open on one bucket.
pub struct Segments {
    table: u32,
    width: u64,
    interval: u64,
    trees: Vec<Tree>,
    /// The open buckets and their pool tree.
    open: BTreeMap<u64, usize>,
}

impl Segments {
    /// The segments of table `table`, whose own tree id is below
    /// [`BUCKET_TREES`], in buckets `width` units of its time column wide,
    /// with a pool of `open_max` trees of rows of `schema` as `Tree::new`
    /// builds them.
    // shortcut: an instance built at a checkpoint opens no bucket, so a bucket
    // whose levels were over their targets there starts its compactions only
    // at its next write, unlike on a replica that did not restart; the
    // recovery that rebuilds a shard's trees from the manifest must reopen
    // those buckets (at most `open_max`: a released tree is within them).
    pub fn new(
        table: u32,
        width: u64,
        open_max: usize,
        schema: &Schema,
        capacity: u32,
        interval: u64,
        rows_max: u64,
    ) -> Segments {
        assert!(table < BUCKET_TREES && open_max > 0 && i64::try_from(width).is_ok());
        Segments {
            table,
            width,
            interval,
            trees: (0..open_max)
                .map(|_| Tree::new(CLOSED, schema.clone(), capacity, interval, rows_max))
                .collect(),
            open: BTreeMap::new(),
        }
    }

    /// The bucket of time `time` in this table.
    pub fn bucket(&self, time: i64) -> u64 {
        bucket(time, self.width)
    }

    /// The open buckets and their trees, in bucket order.
    pub fn open(&self) -> impl Iterator<Item = (u64, &Tree)> {
        self.open.iter().map(|(&b, &slot)| (b, &self.trees[slot]))
    }

    /// The pool, open trees and released ones, for the caller to run their
    /// flush and compaction steps; a released tree has none.
    pub fn trees_mut(&mut self) -> &mut [Tree] {
        &mut self.trees
    }

    /// Compaction steps the caller runs after each op for each pool tree.
    pub fn quota(&self) -> u64 {
        self.trees[0].quota()
    }

    /// Inserts `key` with `value`, written at `timestamp`, into the tree of
    /// the bucket of time `time`, opening the bucket if it is not open, or
    /// returns why not and changes nothing. A key whose row does not fit an
    /// empty memtable fails an assertion, so opening a bucket never fails
    /// after the manifest has given it a tree.
    pub fn insert(
        &mut self,
        manifest: &mut Manifest,
        time: i64,
        key: &[u8],
        value: &[u8],
        timestamp: u64,
    ) -> Result<(), Refused> {
        let b = self.bucket(time);
        let slot = match self.open.get(&b) {
            Some(&slot) => slot,
            None => {
                let slot = (self.trees.iter().position(|t| t.id == CLOSED)).ok_or(Refused::Busy)?;
                let tree = match manifest.bucket(self.table, b) {
                    Some(tree) => tree,
                    // Buckets never take the room the pool's flushes need, so
                    // a beat never finds the manifest full of them.
                    None if manifest.free() <= self.trees.len() => {
                        return Err(Refused::ManifestFull);
                    }
                    None => (manifest.add_bucket(self.table, b))
                        .map_err(|Full| Refused::ManifestFull)?,
                };
                self.trees[slot].rename(tree);
                self.open.insert(b, slot);
                let inserted = self.trees[slot].insert(key, value, timestamp);
                assert!(inserted.is_ok(), "a row fits an empty memtable");
                return Ok(());
            }
        };
        (self.trees[slot].insert(key, value, timestamp)).map_err(|memtable::Full| Refused::Full)
    }

    /// `Tree::beat` of every open tree, in bucket order, for segments alone
    /// in their free set: [`Segments::beat_install`], then
    /// [`Segments::beat_reserve`].
    pub fn beat(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &mut Manifest,
    ) -> Result<(), tree::Refused> {
        self.beat_install(op, set, manifest)?;
        self.beat_reserve(op, set, manifest)
    }

    /// `Tree::beat_install` of every open tree, in bucket order. A shard
    /// runs it for every tree it holds, these and its others, before any
    /// part that reserves. A refusal leaves the trees before it beaten, as
    /// a shard's other trees would be; it is not called again at the same
    /// op, and the next interval's beat takes what was left.
    pub fn beat_install(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &mut Manifest,
    ) -> Result<(), tree::Refused> {
        for &slot in self.open.values() {
            self.trees[slot].beat_install(op, set, manifest)?;
        }
        Ok(())
    }

    /// `Tree::beat_reserve` of every open tree, in bucket order. A refusal
    /// leaves the trees before it reserved; it is not called again at the
    /// same op, and the next interval's beat takes what was left.
    pub fn beat_reserve(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &Manifest,
    ) -> Result<(), tree::Refused> {
        for &slot in self.open.values() {
            self.trees[slot].beat_reserve(op, set, manifest)?;
        }
        Ok(())
    }

    /// `Tree::finish` of every open tree, at the checkpoint.
    pub fn finish(&mut self, set: &mut FreeSet, manifest: &mut Manifest) -> Result<(), Full> {
        for &slot in self.open.values() {
            self.trees[slot].finish(set, manifest)?;
        }
        Ok(())
    }

    /// `Tree::compact` of every open tree, in bucket order; then, at the
    /// start of a half interval, releases every open tree that has nothing
    /// in flight. The bucket keeps its tree id and its parts in the
    /// manifest, and the next write to it opens it again.
    pub fn compact(
        &mut self,
        op: u64,
        set: &mut FreeSet,
        manifest: &Manifest,
    ) -> Result<(), NoSpace> {
        for &slot in self.open.values() {
            self.trees[slot].compact(op, set, manifest)?;
        }
        if op.is_multiple_of(self.interval / 2) {
            let trees = &mut self.trees;
            self.open.retain(|_, &mut slot| {
                let idle = trees[slot].idle(manifest);
                if idle {
                    trees[slot].rename(CLOSED);
                }
                !idle
            });
        }
        Ok(())
    }
}

/// A scan of a segmented table: the buckets of its time range in ascending
/// order, each a [`Scan`] of the bucket's tree in key order. It opens the
/// tree of no other bucket.
///
/// shortcut: each bucket is pinned when the scan reaches it, so a row
/// written after the start into a bucket not reached yet is returned; pin
/// every bucket at the start, or filter by `_ts`, once rows carry it (part
/// format, document 01 section 4).
pub struct SegmentScan {
    scan: Scan,
    table: u32,
    low: Bound<Vec<u8>>,
    high: Bound<Vec<u8>>,
    /// The last bucket of the time range, and the one being read.
    last: u64,
    current: Option<u64>,
    /// Whether the bucket being read has returned a row.
    returned: bool,
    /// Trees started, and parts opened by the scans before the current one.
    trees: u64,
    parts: u64,
}

impl SegmentScan {
    /// A scan of the trees of `segments`, with the buffers of one.
    pub fn new(segments: &Segments) -> SegmentScan {
        SegmentScan {
            scan: Scan::new(&segments.trees[0]),
            table: segments.table,
            low: Bound::Unbounded,
            high: Bound::Unbounded,
            last: 0,
            current: None,
            returned: false,
            trees: 0,
            parts: 0,
        }
    }

    /// Starts the scan of the rows within `keys` in the buckets that meet
    /// the times `times`, in the time column's units. A bucket selects its
    /// rows whole: the caller's predicate keeps those within `times`.
    pub fn start(
        &mut self,
        segments: &Segments,
        manifest: &Manifest,
        keys: (Bound<&[u8]>, Bound<&[u8]>),
        times: RangeInclusive<i64>,
    ) {
        assert_eq!(segments.table, self.table, "the scan's table");
        self.low = keys.0.map(<[u8]>::to_vec);
        self.high = keys.1.map(<[u8]>::to_vec);
        (self.trees, self.parts, self.current) = (0, 0, None);
        if times.is_empty() {
            return;
        }
        self.last = segments.bucket(*times.end());
        self.next(
            segments,
            manifest,
            Some(segments.bucket(*times.start())),
            None,
        );
    }

    /// Starts the scan of the first bucket from `from` on, within the time
    /// range, with the low bound `after` instead of the scan's if given;
    /// `false` when no bucket is left.
    fn next(
        &mut self,
        segments: &Segments,
        manifest: &Manifest,
        from: Option<u64>,
        after: Option<&[u8]>,
    ) -> bool {
        if self.current.is_some() {
            self.parts += self.scan.opened();
        }
        let found = from.and_then(|from| {
            let (buckets, _) = manifest.buckets(self.table, from..=self.last.max(from));
            buckets.first().filter(|b| b.bucket <= self.last).copied()
        });
        self.current = found.map(|b| b.bucket);
        self.returned = after.is_some();
        let Some(b) = found else {
            return false;
        };
        let low = after.map_or(self.low.as_ref().map(Vec::as_slice), Bound::Excluded);
        let keys = (low, self.high.as_ref().map(Vec::as_slice));
        match segments.open.get(&b.bucket) {
            Some(&slot) => self
                .scan
                .start(&segments.trees[slot], manifest, keys, 0..=u64::MAX),
            None => self.scan.start_closed(b.tree, manifest, keys, 0..=u64::MAX),
        }
        self.trees += 1;
        true
    }

    /// The next step: a row, a block to read and hand to
    /// [`SegmentScan::read`], the end, or expiry, as [`Scan::step`].
    pub fn step(&mut self, segments: &Segments, manifest: &Manifest) -> Step<'_> {
        loop {
            let Some(current) = self.current else {
                return Step::End;
            };
            if self.scan.expired(manifest) || !self.scan.finished() {
                let step = self.scan.step(manifest);
                self.returned |= matches!(step, Step::Row(..));
                return step;
            }
            self.next(segments, manifest, current.checked_add(1), None);
        }
    }

    /// The content of the block the last step asked to read, as
    /// [`Scan::read`].
    pub fn read(&mut self, manifest: &Manifest, content: &[u8]) -> Result<(), Expired> {
        self.scan.read(manifest, content)
    }

    /// After [`Step::Expired`], starts again after `key`, the last key the
    /// scan returned, in the bucket it was reading: the rest of that bucket,
    /// or all of it if it returned no row (`key` is then of a bucket before,
    /// and may sort after its rows), then the later buckets whole. Every
    /// later row comes back once.
    pub fn resume(&mut self, segments: &Segments, manifest: &Manifest, key: &[u8]) {
        let current = self.current.expect("a bucket being read");
        let after = self.returned.then_some(key);
        self.next(segments, manifest, Some(current), after);
    }

    /// The bucket being read, if any.
    pub fn bucket(&self) -> Option<u64> {
        self.current
    }

    /// The trees the scan has started since [`SegmentScan::start`]: one per
    /// bucket it reached, and one more for each resume.
    pub fn trees(&self) -> u64 {
        self.trees
    }

    /// The parts whose header the scan has read since it started.
    pub fn parts(&self) -> u64 {
        // Past the last bucket, the inner scan's count is in `parts`.
        self.parts + self.current.map_or(0, |_| self.scan.opened())
    }
}

#[cfg(test)]
mod tests;
