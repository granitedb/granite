//! Memtable flush on a simulated disk (T1.2.3): trees whose flushes write
//! level-0 parts through the grid of a manifest [`Store`], and the `flush`
//! scenario of the seed runner, which crashes it during a flush.
//!
//! Each seed runs [`OPS`] ops of random rows into [`TREES`] trees, with a
//! few flush steps between ops, a beat every [`INTERVAL`] ops and a
//! checkpoint every [`CHECKPOINT`], once without a crash to find the steps
//! taken while a flush is in progress, then again with a crash at one of
//! those steps drawn from the seed, tearing the writes in flight. The
//! checker, after recovery and again after replaying the ops since the
//! durable checkpoint: every block the free set holds is a block of a live
//! part, of the manifest's log or of the free set's encoding, and every
//! part's blocks are held (no block leaked or lost); after the replay the
//! manifest, its root and the free set equal the run without a crash; and
//! every part holds exactly the newest row of each key written in its ops,
//! read back from the disk (no row lost, none duplicated).
//!
//! Injected bugs at T1.2.3, on the minimal part, both failing seed 0 (the
//! counts differ on parts of format 5): a flush that also acquires one block
//! it never writes, "the free set holds 94 blocks, the parts, the log and
//! the free set 70"; a flush that skips the row after each data block but
//! counts it, "the part at 67 is not its 5 rows in order".

use std::collections::BTreeMap;

use zerocopy::{FromZeros, IntoBytes};

use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header, VERSION};
use granite_columnar::codec::{Kind, Type};
use granite_columnar::part::{Header as PartHeader, Layout, Schema, WIDTH_MAX};
use granite_io::message_pool::{Message, MessagePool};
use granite_lsm::compaction::Io;
use granite_lsm::manifest::{Manifest, Part};
use granite_lsm::tree::{TS, Tree, rows_limit};
use granite_storage::free_set::CONTENT_SIZE;
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE};

use crate::manifest::{Crashed, PARTS_MAX, ROOT, Store, draw};
use crate::runner::{Event as LogEvent, Failure, Log, POOL, Scenario};
use crate::storage::Faults;

/// Trees of the shard.
pub const TREES: u32 = 2;
/// Ops between beats, between checkpoints, and of a seed; each a multiple
/// of the one before.
pub const INTERVAL: u64 = 4;
pub const CHECKPOINT: u64 = 16;
pub const OPS: u64 = 48;
/// Bytes of each memtable: an interval's rows of the longest values fit.
pub const CAPACITY: u32 = 2 << 20;
/// Keys of a tree.
pub const KEYS: u64 = 128;
/// Salts of the rows' and the steps' draws.
const ROWS: u64 = 0x726f_7773;
const STEPS: u64 = 0x7374_6570;

/// The rows of op `op`: up to 6 (tree, key, value), the value beginning
/// with the op. `long` values have up to 60,000 bytes, so a part takes several data
/// blocks, the others up to 40.
pub fn rows(seed: u64, op: u64, long: bool) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
    let mut random = draw(seed ^ ROWS, op);
    let value_max = if long { 60_000 } else { 32 };
    (0..random.next_u64() % 7)
        .map(|_| {
            let tree = (random.next_u64() % u64::from(TREES)) as usize;
            let key = (random.next_u64() % KEYS).to_be_bytes().to_vec();
            let mut value = op.to_le_bytes().to_vec();
            value.resize(8 + (random.next_u64() % value_max) as usize, op as u8);
            (tree, key, value)
        })
        .collect()
}

/// The longest value of the trees' rows: the most a part schema of one
/// Bytes column allows, its row of `_ts`, a slot and the value with the
/// two codec ids and a byte more within [`WIDTH_MAX`].
pub const VALUE_MAX: u32 = WIDTH_MAX as u32 - 8 - 8 - 3;
/// Bytes of the column's slot before its value in a row.
const SLOT: usize = 8;

/// The schema of the trees' rows: one Bytes column, in a group of its
/// own.
pub fn schema() -> Schema {
    let bytes = Type {
        kind: Kind::Bytes(VALUE_MAX),
        nullable: false,
    };
    Schema::new(0, &[bytes], Layout::Columnar)
}

/// The row of [`schema`] whose column holds `value`, as a tree takes it.
pub fn encoded(value: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    schema().table_row(&[Some(value)], &mut out);
    out
}

/// The column's value in `row`, a row of [`schema`] without `_ts`, as a
/// tree returns it.
pub fn value(row: &[u8]) -> &[u8] {
    &row[SLOT..]
}

/// How a [`Shard`] runs: the ops between beats and between checkpoints,
/// the bytes of a memtable, the rows of a part, and whether its trees
/// compact (`crate::compaction`).
#[derive(Clone, Copy)]
pub struct Shape {
    pub interval: u64,
    pub capacity: u32,
    pub checkpoint: u64,
    pub rows_max: u64,
    pub compact: bool,
}

/// The `flush` scenario's shape: no compaction, parts of as many rows as
/// [`schema`] allows ([`rows_limit`]).
pub fn flush_shape() -> Shape {
    Shape {
        interval: INTERVAL,
        capacity: CAPACITY,
        checkpoint: CHECKPOINT,
        rows_max: rows_limit(&schema()),
        compact: false,
    }
}

/// A shard's trees and manifest on a [`Store`].
pub struct Shard<'a> {
    pub store: Store<'a>,
    pub manifest: Manifest,
    pub trees: Vec<Tree>,
    pub shape: Shape,
    pool: &'a MessagePool,
    /// Steps the store took while a flush was in progress, and while a
    /// compaction was.
    pub flushing: Vec<u64>,
    pub compacting: Vec<u64>,
    /// Blocks the flushes and the compactions wrote, and read.
    pub written: u64,
    pub read: u64,
}

impl<'a> Shard<'a> {
    pub fn new(store: Store<'a>, manifest: Manifest, pool: &'a MessagePool) -> Shard<'a> {
        Shard::with(store, manifest, pool, flush_shape())
    }

    pub fn with(
        store: Store<'a>,
        manifest: Manifest,
        pool: &'a MessagePool,
        shape: Shape,
    ) -> Shard<'a> {
        Shard {
            store,
            manifest,
            trees: (0..TREES)
                .map(|id| Tree::new(id, schema(), shape.capacity, shape.interval, shape.rows_max))
                .collect(),
            shape,
            pool,
            flushing: Vec::new(),
            compacting: Vec::new(),
            written: 0,
            read: 0,
        }
    }

    /// Records the steps from `from` on as taken during a flush, or a
    /// compaction, if one is in progress.
    fn note(&mut self, from: u64) {
        if self.trees.iter().any(Tree::flushing) {
            self.flushing.extend(from + 1..=self.store.steps);
        }
        if self.trees.iter().any(Tree::compacting) {
            self.compacting.extend(from + 1..=self.store.steps);
        }
    }

    /// Runs one compaction step of tree `t`; `false` once it has none left.
    /// A read waits for the writes in flight first, as the store reads one
    /// block at a time.
    pub fn compact_step(&mut self, t: usize) -> Result<bool, Crashed> {
        let mut block = self.pool.acquire().expect("a buffer");
        let bytes = &mut block.bytes_mut().expect("unshared")[..BLOCK_SIZE];
        let from = self.store.steps;
        let step = self.trees[t].compact_step(&mut self.store.set, bytes);
        match step.expect("parts of the format") {
            None => Ok(false),
            Some(Io::Chunk) => Ok(true),
            Some(Io::Read(reference, kind)) => {
                drop(block);
                let waited = self.store.wait();
                self.note(from);
                waited?;
                let block = self
                    .store
                    .read(reference, kind)
                    .expect("an input reads back");
                self.trees[t]
                    .compact_read(&self.store.set, &block.bytes()[HEADER_SIZE..BLOCK_SIZE])
                    .expect("parts of the format");
                self.read += 1;
                Ok(true)
            }
            Some(Io::Write(address, kind)) => {
                let reference = self.store.write(address, kind, block);
                self.note(from);
                self.trees[t].compact_written(reference?);
                self.written += 1;
                Ok(true)
            }
        }
    }

    /// Runs one step of tree `t`'s flush; `false` once it has none left.
    pub fn step(&mut self, t: usize) -> Result<bool, Crashed> {
        let mut block = self.pool.acquire().expect("a buffer");
        let bytes = &mut block.bytes_mut().expect("unshared")[..BLOCK_SIZE];
        let tree = &mut self.trees[t];
        let (address, kind) = match tree.step(&mut self.store.set, bytes) {
            None => return Ok(false),
            Some(Io::Chunk) => return Ok(true),
            Some(Io::Write(address, kind)) => (address, kind),
            Some(Io::Read(..)) => unreachable!("a flush reads nothing"),
        };
        let from = self.store.steps;
        let reference = self.store.write(address, kind, block);
        self.note(from);
        self.trees[t].written(reference?);
        self.written += 1;
        Ok(true)
    }

    /// Runs every step left of every flush and waits for their writes.
    pub fn flush(&mut self) -> Result<(), Crashed> {
        for t in 0..self.trees.len() {
            while self.step(t)? {}
        }
        let from = self.store.steps;
        let waited = self.store.wait();
        self.note(from);
        waited
    }

    /// Whether the write entry point takes op `op`: not when its prepare
    /// would overwrite, in the log, an op the durable checkpoint does not
    /// cover. Until then writes are held back (document 01 section 7).
    pub fn admits(&self, op: u64) -> bool {
        op <= self.store.committed.op + FORMAT.wal_slot_count
    }

    /// Appends op `op` of `rows` to the log, which the entry point must
    /// admit, and waits until it is durable: the op is acknowledged.
    pub fn prepare(&mut self, op: u64, rows: &[(usize, Vec<u8>, Vec<u8>)]) -> Result<(), Crashed> {
        assert!(self.admits(op), "writes are held back");
        let parent = self
            .store
            .wal
            .header_of(op - 1)
            .map_or(ROOT, |h| h.checksum.get());
        self.store.append(prepare(self.pool, op, parent, rows))
    }

    /// Op `op` through the log: [`Shard::prepare`], then [`Shard::apply`].
    pub fn submit(
        &mut self,
        seed: u64,
        op: u64,
        rows: &[(usize, Vec<u8>, Vec<u8>)],
    ) -> Result<(), Crashed> {
        self.prepare(op, rows)?;
        self.apply(seed, op, rows)
    }

    /// After a recovery whose log's head is `head`: starts the compactions
    /// that start after the durable checkpoint, then replays each op after
    /// it from the log into the memtables.
    pub fn replay(&mut self, seed: u64, head: u64) -> Result<(), Crashed> {
        let from = self.store.committed.op;
        if self.shape.compact {
            for tree in &mut self.trees {
                tree.compact(from, &mut self.store.set, &self.manifest)
                    .expect("room");
            }
        }
        for op in from + 1..=head {
            let rows = body(&self.store.read_prepare(op)?);
            self.apply(seed, op, &rows)?;
        }
        Ok(())
    }

    /// Op `op` of seed `seed`, with the rows of the `flush` scenario's
    /// workload: see [`Shard::apply`].
    pub fn op(&mut self, seed: u64, op: u64, long: bool) -> Result<(), Crashed> {
        self.apply(seed, op, &rows(seed, op, long))
    }

    /// Op `op`: `rows` into their trees, a few flush steps drawn from `seed`
    /// as the slices fall, each tree's quota of compaction steps, the beat,
    /// the checkpoint, which finishes the beat's flush first so that it
    /// holds every row up to `op`, and the compactions that start at `op`.
    #[allow(clippy::type_complexity, reason = "rows")]
    pub fn apply(
        &mut self,
        seed: u64,
        op: u64,
        rows: &[(usize, Vec<u8>, Vec<u8>)],
    ) -> Result<(), Crashed> {
        self.store.grow()?;
        for (t, key, value) in rows {
            self.trees[*t]
                .insert(key, &encoded(value), op)
                .expect("room");
        }
        let mut steps = draw(seed ^ STEPS, op);
        for _ in 0..steps.next_u64() % 4 {
            self.step((steps.next_u64() % u64::from(TREES)) as usize)?;
        }
        let Shape {
            interval,
            checkpoint,
            compact,
            ..
        } = self.shape;
        for t in 0..self.trees.len() {
            for _ in 0..if compact { self.trees[t].quota() } else { 0 } {
                if !self.compact_step(t)? {
                    break;
                }
            }
        }
        if op.is_multiple_of(interval / 2) {
            for t in 0..self.trees.len() {
                assert!(!self.compact_step(t)?, "the quota suffices");
            }
            if op.is_multiple_of(interval) {
                self.flush()?;
            }
            let from = self.store.steps;
            let waited = self.store.wait();
            self.note(from);
            waited?;
            // Every tree gives its reservations back before any reserves.
            for tree in &mut self.trees {
                tree.beat_install(op, &mut self.store.set, &mut self.manifest)
                    .expect("room");
            }
            for tree in &mut self.trees {
                tree.beat_reserve(op, &mut self.store.set, &mut self.manifest)
                    .expect("room");
            }
        }
        if op.is_multiple_of(checkpoint) {
            self.flush()?;
            for tree in &mut self.trees {
                tree.finish(&mut self.store.set, &mut self.manifest)
                    .expect("room");
            }
            self.store.checkpoint(&mut self.manifest, op)?;
        }
        if compact {
            for tree in &mut self.trees {
                tree.compact(op, &mut self.store.set, &self.manifest)
                    .expect("room");
            }
        }
        Ok(())
    }
}

/// Op `op`'s prepare, chained to `parent`, its body `rows`: each its tree
/// (`u8`), key length (`u16`), value length (`u32`), key and value.
pub fn prepare(
    pool: &MessagePool,
    op: u64,
    parent: u128,
    rows: &[(usize, Vec<u8>, Vec<u8>)],
) -> Message {
    let header_size = FORMAT.header_size as usize;
    let mut message = pool.acquire().expect("a buffer");
    let bytes = message.bytes_mut().expect("unshared");
    let mut end = header_size;
    for (t, key, value) in rows {
        let mut put = |field: &[u8]| {
            bytes[end..end + field.len()].copy_from_slice(field);
            end += field.len();
        };
        put(&[*t as u8]);
        put(&(key.len() as u16).to_le_bytes());
        put(&(value.len() as u32).to_le_bytes());
        put(key);
        put(value);
    }
    let mut header = Header::new_zeroed();
    header.command = Command::Prepare as u8;
    header.version = VERSION;
    header.op = op.into();
    header.parent = parent.into();
    header.seal(&bytes[header_size..end]);
    bytes[..header_size].copy_from_slice(header.as_bytes());
    bytes[end..end.next_multiple_of(FORMAT.sector_size as usize)].fill(0);
    message
}

/// The rows of a prepare built by [`prepare`].
pub fn body(prepare: &Message) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
    let bytes = prepare.bytes();
    let size = Header::decode(bytes).expect("a prepare").size.get() as usize;
    let mut at = FORMAT.header_size as usize;
    let mut rows = Vec::new();
    while at < size {
        let mut take = |n: usize| {
            at += n;
            &bytes[at - n..at]
        };
        let t = usize::from(take(1)[0]);
        let key = u16::from_le_bytes(take(2).try_into().expect("2 bytes")) as usize;
        let value = u32::from_le_bytes(take(4).try_into().expect("4 bytes")) as usize;
        rows.push((t, take(key).to_vec(), take(value).to_vec()));
    }
    rows
}

/// The blocks and the visible rows of `part`, read from the disk.
#[allow(clippy::type_complexity, reason = "blocks and rows")]
pub fn read(store: &mut Store, part: &Part) -> Result<(Vec<u64>, Vec<(Vec<u8>, Vec<u8>)>), String> {
    let fail = |what: &str, e: &dyn std::fmt::Debug| {
        format!("{what} of the part at {}: {e:?}", part.header.address)
    };
    let header = store
        .read(part.header, BlockType::PartHeader)
        .map_err(|e| fail("header", &e))?;
    let header = PartHeader::decode(&header.bytes()[HEADER_SIZE..BLOCK_SIZE])
        .map_err(|e| fail("the header", &e))?;
    let mut blocks = vec![part.header.address];
    let mut contents = Vec::new();
    for &reference in &header.blocks {
        let block = store
            .read(reference, BlockType::PartData)
            .map_err(|e| fail("a block", &e))?;
        blocks.push(reference.address);
        contents.push(block.bytes()[HEADER_SIZE..BLOCK_SIZE].to_vec());
    }
    let contents: Vec<&[u8]> = contents.iter().map(Vec::as_slice).collect();
    let mut rows: Vec<(Vec<u8>, Vec<u8>)> = (header.rows(&contents, &[]))
        .map_err(|e| fail("the rows", &e))?
        .into_iter()
        .map(|(k, v)| (k, v[TS + SLOT..].to_vec()))
        .collect();
    let count = header.rows;
    if rows.len() as u64 != count || !rows.is_sorted_by(|a, b| a.0 < b.0) {
        return Err(format!(
            "the part at {} is not its {count} rows in order",
            part.header.address
        ));
    }
    // Only the rows inside the part's manifest key range are visible.
    rows.retain(|(k, _)| part.key_min <= *k && *k <= part.key_max);
    Ok((blocks, rows))
}

pub type Rows = BTreeMap<Vec<u8>, Vec<u8>>;
pub type Found<'a> = BTreeMap<&'a [u8], &'a [u8]>;

/// Reads through the memtables and the parts of one shard; each part is
/// read from the disk once, as parts never change.
#[derive(Default)]
pub struct Reader {
    parts: BTreeMap<(u64, u128), Rows>,
}

impl Reader {
    /// Reads every part `parts` names that is not read yet.
    pub fn read(&mut self, store: &mut Store, parts: &[Part]) {
        for part in parts {
            let id = (part.header.address, part.header.checksum);
            self.parts.entry(id).or_insert_with(|| {
                let (_, rows) = read(store, part).expect("the part reads back");
                rows.into_iter().collect()
            });
        }
    }

    pub fn rows(&self, part: &Part) -> &Rows {
        &self.parts[&(part.header.address, part.header.checksum)]
    }

    /// The newest value of `key` in tree `t`.
    pub fn get<'a>(&'a mut self, shard: &'a mut Shard, t: usize, key: &[u8]) -> Option<&'a [u8]> {
        let mut parts = Vec::new();
        shard
            .manifest
            .for_key(t as u32, key, |p| parts.push(p.clone()));
        self.read(&mut shard.store, &parts);
        let (this, shard) = (&*self, &*shard);
        shard.trees[t].get(key).map(value).or_else(|| {
            parts
                .iter()
                .find_map(|p| this.rows(p).get(key).map(Vec::as_slice))
        })
    }

    /// The newest value of every key of tree `t` from `min` to `max`.
    pub fn range<'a>(
        &'a mut self,
        shard: &'a mut Shard,
        t: usize,
        min: &[u8],
        max: &[u8],
    ) -> Found<'a> {
        let mut parts = Vec::new();
        shard
            .manifest
            .for_range(t as u32, min, max, |p| parts.push(p.clone()));
        self.read(&mut shard.store, &parts);
        let (this, shard) = (&*self, &*shard);
        let mut found = Found::new();
        let (mutable, frozen) = shard.trees[t].memtables();
        for memtable in [Some(mutable), frozen].into_iter().flatten() {
            for (key, row) in memtable.iter_from(min).take_while(|(k, _)| *k <= max) {
                found.entry(key).or_insert(value(&row[TS..]));
            }
        }
        for part in &parts {
            for (key, value) in this.rows(part).range(min.to_vec()..=max.to_vec()) {
                found.entry(key).or_insert(value);
            }
        }
        found
    }
}

/// The model's rows from `min` to `max`.
pub fn model_range<'a>(model: &'a Rows, min: &[u8], max: &[u8]) -> Found<'a> {
    model
        .range(min.to_vec()..=max.to_vec())
        .map(|(k, v)| (&k[..], &v[..]))
        .collect()
}

fn fail(message: String) -> Failure {
    Failure {
        checker: "flush",
        message,
    }
}

/// Checks that the free set holds exactly the blocks of the live parts, the
/// manifest's log and the free set's own encoding.
pub(crate) fn blocks_held(shard: &mut Shard) -> Result<(), Failure> {
    let mut known = shard.manifest.blocks().len() as u64;
    for part in shard.manifest.parts().cloned().collect::<Vec<_>>() {
        let (blocks, _) = read(&mut shard.store, &part).map_err(fail)?;
        if let Some(b) = blocks.iter().find(|&&b| !shard.store.set.is_acquired(b)) {
            return Err(fail(format!("block {b} of a live part is free")));
        }
        known += blocks.len() as u64;
    }
    let grid = shard.store.set.grid().blocks();
    known += (grid / 64).div_ceil((CONTENT_SIZE as u64 - 32) / 8);
    let held = grid - shard.store.set.free();
    if held != known {
        return Err(fail(format!(
            "the free set holds {held} blocks, the parts, the log and the free set {known}"
        )));
    }
    Ok(())
}

/// Checks that every part holds the newest row of each key its ops wrote
/// to its tree, and nothing else.
fn rows_exact(shard: &mut Shard, seed: u64, long: bool) -> Result<(), Failure> {
    for part in shard.manifest.parts().cloned().collect::<Vec<_>>() {
        let mut expected = BTreeMap::new();
        for op in part.timestamp_min..=part.timestamp_max {
            for (t, key, value) in rows(seed, op, long) {
                if t as u32 == part.tree {
                    expected.insert(key, value);
                }
            }
        }
        let (_, rows) = read(&mut shard.store, &part).map_err(fail)?;
        if rows != expected.into_iter().collect::<Vec<_>>() {
            let wrote = rows.len();
            return Err(fail(format!(
                "part {} of tree {} (ops {} to {}) holds {wrote} rows, its ops wrote others",
                part.header.address, part.tree, part.timestamp_min, part.timestamp_max
            )));
        }
    }
    Ok(())
}

/// Runs one seed: see the module's documentation.
pub fn run(seed: u64, log: &mut Log, pool: &MessagePool) -> Result<(), Failure> {
    let faults = Faults {
        torn_writes: true,
        ..Faults::default()
    };
    let long = seed.is_multiple_of(2);
    let mut clean = Shard::new(
        Store::new(seed, faults, pool),
        Manifest::new(PARTS_MAX),
        pool,
    );
    for n in 1..=OPS {
        clean.op(seed, n, long).expect("no crash");
    }
    let steps = clean.store.steps;
    log.push(
        steps,
        LogEvent::Note("steps during flushes", clean.flushing.len() as u64),
    );
    let mut random = draw(seed, u64::MAX);
    let crash_at = clean.flushing[(random.next_u64() % clean.flushing.len() as u64) as usize];
    let mut shard = Shard::new(
        Store::new(seed, faults, pool),
        Manifest::new(PARTS_MAX),
        pool,
    );
    shard.store.crash_at = crash_at;
    let crashed = (1..=OPS).find(|&n| shard.op(seed, n, long).is_err());
    let at = crashed.expect("the crash step is reached");
    let now = steps + shard.store.steps;
    log.push(now, LogEvent::Note("crash at op", at));
    for fault in shard.store.disk.faults() {
        log.push(now, LogEvent::Storage { node: 0, fault });
    }

    // Restart: the memtables are gone, the checkpoint holds the rest.
    let mut store = shard.store;
    store.crash_at = u64::MAX;
    store.recover();
    let committed = store.committed.clone();
    let manifest = store
        .load(committed.manifest)
        .map_err(|(r, e)| fail(format!("block {} of the manifest: {e:?}", r.address)))?;
    log.push(now, LogEvent::Note("recovered op", committed.op));
    let mut shard = Shard::new(store, manifest, pool);
    blocks_held(&mut shard)?;
    rows_exact(&mut shard, seed, long)?;
    for n in committed.op + 1..=OPS {
        shard.op(seed, n, long).expect("no crash");
    }
    blocks_held(&mut shard)?;
    rows_exact(&mut shard, seed, long)?;
    let grid = clean.store.set.grid().blocks();
    let same_set = shard.store.set.free() == clean.store.set.free()
        && (1..=grid).all(|b| shard.store.set.is_acquired(b) == clean.store.set.is_acquired(b));
    if !shard.manifest.parts().eq(clean.manifest.parts())
        || shard.store.committed.manifest != clean.store.committed.manifest
        || !same_set
    {
        return Err(fail(String::from(
            "after replay the parts or the free set differ from the run without a crash",
        )));
    }
    log.push(
        steps + shard.store.steps,
        LogEvent::Note("parts", shard.manifest.len() as u64),
    );
    Ok(())
}

pub const SCENARIO: Scenario = Scenario {
    name: "flush",
    pool: POOL,
    swarm: |seed| {
        let values = if seed.is_multiple_of(2) {
            "values up to 60,000 bytes"
        } else {
            "values up to 40 bytes"
        };
        format!("one replica, two trees, {values}, a crash with torn writes during a flush")
    },
    run,
};
