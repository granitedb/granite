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
//! Injected bugs, both failing seed 0: a flush that also acquires one block
//! it never writes, "the free set holds 94 blocks, the parts, the log and
//! the free set 70"; a flush that skips the row after each data block but
//! counts it, "the part at 67 is not its 5 rows in order".

use std::collections::BTreeMap;

use granite_io::message_pool::MessagePool;
use granite_lsm::manifest::{Manifest, Part};
use granite_lsm::part;
use granite_lsm::tree::Tree;
use granite_storage::free_set::CONTENT_SIZE;
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE};

use crate::manifest::{Crashed, PARTS_MAX, Store, draw};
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

/// A shard's trees and manifest on a [`Store`].
pub struct Shard<'a> {
    pub store: Store<'a>,
    pub manifest: Manifest,
    pub trees: Vec<Tree>,
    pool: &'a MessagePool,
    /// Steps the store took while a flush was in progress.
    pub flushing: Vec<u64>,
}

impl<'a> Shard<'a> {
    pub fn new(store: Store<'a>, manifest: Manifest, pool: &'a MessagePool) -> Shard<'a> {
        Shard {
            store,
            manifest,
            trees: (0..TREES)
                .map(|id| Tree::new(id, CAPACITY, INTERVAL))
                .collect(),
            pool,
            flushing: Vec::new(),
        }
    }

    /// Records the steps from `from` on as taken during a flush, if one is
    /// in progress.
    fn note(&mut self, from: u64) {
        if self.trees.iter().any(Tree::flushing) {
            self.flushing.extend(from + 1..=self.store.steps);
        }
    }

    /// Runs one step of tree `t`'s flush; `false` once it has none left.
    pub fn step(&mut self, t: usize) -> Result<bool, Crashed> {
        let mut block = self.pool.acquire().expect("a buffer");
        let content = &mut block.bytes_mut().expect("unshared")[HEADER_SIZE..BLOCK_SIZE];
        let tree = &mut self.trees[t];
        let Some((address, kind)) = tree.step(&mut self.store.set, content) else {
            return Ok(false);
        };
        let from = self.store.steps;
        let reference = self.store.write(address, kind, block);
        self.note(from);
        self.trees[t].written(reference?);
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

    /// Op `op` of seed `seed`: its rows, a few flush steps as the slices
    /// fall, the beat, and the checkpoint, which finishes the beat's flush
    /// first so that it holds every row up to `op`.
    pub fn op(&mut self, seed: u64, op: u64, long: bool) -> Result<(), Crashed> {
        self.store.grow()?;
        for (t, key, value) in rows(seed, op, long) {
            self.trees[t].insert(&key, &value, op).expect("room");
        }
        let mut steps = draw(seed ^ STEPS, op);
        for _ in 0..steps.next_u64() % 4 {
            self.step((steps.next_u64() % u64::from(TREES)) as usize)?;
        }
        if op.is_multiple_of(INTERVAL) {
            self.flush()?;
            for tree in &mut self.trees {
                tree.beat(op, &mut self.store.set, &mut self.manifest)
                    .expect("room");
            }
        }
        if op.is_multiple_of(CHECKPOINT) {
            self.flush()?;
            for tree in &mut self.trees {
                tree.finish(&mut self.store.set, &mut self.manifest)
                    .expect("room");
            }
            self.store.checkpoint(&mut self.manifest, op)?;
        }
        Ok(())
    }
}

/// The blocks and the rows of `part`, read from the disk.
#[allow(clippy::type_complexity, reason = "blocks and rows")]
pub fn read(store: &mut Store, part: &Part) -> Result<(Vec<u64>, Vec<(Vec<u8>, Vec<u8>)>), String> {
    let fail = |what: &str, e| format!("{what} of the part at {}: {e:?}", part.header.address);
    let header = store
        .read(part.header, BlockType::PartHeader)
        .map_err(|e| fail("header", e))?;
    let (count, data) = part::header(&header.bytes()[HEADER_SIZE..BLOCK_SIZE]);
    let mut blocks = vec![part.header.address];
    let mut rows = Vec::new();
    for reference in data.collect::<Vec<_>>() {
        let block = store
            .read(reference, BlockType::PartData)
            .map_err(|e| fail("a data block", e))?;
        blocks.push(reference.address);
        rows.extend(
            part::rows(&block.bytes()[HEADER_SIZE..BLOCK_SIZE])
                .map(|(k, v)| (k.to_vec(), v.to_vec())),
        );
    }
    if rows.len() as u64 != count || !rows.is_sorted_by(|a, b| a.0 < b.0) {
        return Err(format!(
            "the part at {} is not its {count} rows in order",
            part.header.address
        ));
    }
    Ok((blocks, rows))
}

fn fail(message: String) -> Failure {
    Failure {
        checker: "flush",
        message,
    }
}

/// Checks that the free set holds exactly the blocks of the live parts, the
/// manifest's log and the free set's own encoding.
fn blocks_held(shard: &mut Shard) -> Result<(), Failure> {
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
