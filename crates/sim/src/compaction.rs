//! Compaction on a simulated disk (T1.2.4): the `compaction` scenario of
//! the seed runner, which crashes a [`Shard`] whose trees compact.
//!
//! Each seed runs [`OPS`] ops, each writing at most one row to each tree,
//! into parts of [`ROWS_MAX`] rows, so the trees reach level 2 and deeper,
//! with a beat every [`INTERVAL`] ops, a checkpoint every [`CHECKPOINT`]
//! and every tree's quota of compaction steps after each op. It runs once
//! without a crash to find the steps taken while a compaction is in
//! progress, then again with a crash at one of those steps drawn from the
//! seed, tearing the writes in flight. The checker, after recovery and
//! again after replaying the ops since the durable checkpoint: every block
//! the free set holds is a block of a live part, of the manifest's log or
//! of the free set's encoding, and every part's blocks are held (no block
//! leaked or lost); reading every tree through its parts, newest first,
//! gives exactly the newest row of each key written up to the checkpoint
//! (no row lost), every part's rows are in strict key order (none
//! duplicated) and every row was written within its part's timestamps;
//! and after the replay the manifest, its root and the free set equal the
//! run without a crash.
//!
//! Injected bugs, both failing seed 0: an install that never releases the
//! last input block, "the free set holds 511 blocks, the parts, the log and
//! the free set 247"; a merge in which the older row wins on equal keys,
//! "tree 0 reads 158 keys through its parts, 158 were written up to op 320,
//! or other values".

use std::collections::BTreeMap;

use granite_io::message_pool::MessagePool;
use granite_lsm::manifest::Manifest;

use crate::flush::{CAPACITY, Shape, Shard, TREES, blocks_held, read};
use crate::manifest::{PARTS_MAX, Store, draw};
use crate::runner::{Event as LogEvent, Failure, Log, POOL, Scenario};
use crate::storage::Faults;

/// Ops between beats, between checkpoints, and of a seed; each a multiple
/// of the one before.
pub const INTERVAL: u64 = 4;
pub const CHECKPOINT: u64 = 16;
pub const OPS: u64 = 320;
/// Rows of a part, and keys of a tree.
pub const ROWS_MAX: u64 = 4;
pub const KEYS: u64 = 250;
const ROWS: u64 = 0x636f_6d70;

pub const SHAPE: Shape = Shape {
    interval: INTERVAL,
    capacity: CAPACITY,
    checkpoint: CHECKPOINT,
    rows_max: ROWS_MAX,
    compact: true,
};

/// The rows of op `op`: for each tree, a row three times in four, of a key
/// drawn uniformly, its value beginning with the op. `long` values have up
/// to 60,000 bytes, so a part takes two data blocks, the others up to 40.
pub fn rows(seed: u64, op: u64, long: bool) -> Vec<(usize, Vec<u8>, Vec<u8>)> {
    let mut random = draw(seed ^ ROWS, op);
    let value_max = if long { 60_000 } else { 32 };
    (0..TREES as usize)
        .filter_map(|tree| {
            let (row, key, size) = (random.next_u64(), random.next_u64(), random.next_u64());
            if row.is_multiple_of(4) {
                return None;
            }
            let mut value = op.to_le_bytes().to_vec();
            value.resize(8 + (size % value_max) as usize, op as u8);
            Some((tree, (key % KEYS).to_be_bytes().to_vec(), value))
        })
        .collect()
}

fn fail(message: String) -> Failure {
    Failure {
        checker: "compaction",
        message,
    }
}

/// Checks that reading every tree through its parts gives the newest row
/// of each key written up to `op`, and that every row lies within its
/// part's timestamps.
fn content(shard: &mut Shard, seed: u64, long: bool, op: u64) -> Result<(), Failure> {
    let mut models = vec![BTreeMap::new(); TREES as usize];
    for n in 1..=op {
        for (t, key, value) in rows(seed, n, long) {
            models[t].insert(key, value);
        }
    }
    let mut found = vec![BTreeMap::new(); TREES as usize];
    for part in shard.manifest.parts().cloned().collect::<Vec<_>>() {
        let (_, rows) = read(&mut shard.store, &part).map_err(fail)?;
        for (key, value) in rows {
            let written = u64::from_le_bytes(value[..8].try_into().expect("8 bytes"));
            if !(part.timestamp_min..=part.timestamp_max).contains(&written) {
                return Err(fail(format!(
                    "part {} of level {} holds a row of op {written}, outside ops {} to {}",
                    part.header.address, part.level, part.timestamp_min, part.timestamp_max
                )));
            }
            // Parts come newest first within a tree.
            found[part.tree as usize].entry(key).or_insert(value);
        }
    }
    for (t, (found, model)) in found.iter().zip(&models).enumerate() {
        if found != model {
            return Err(fail(format!(
                "tree {t} reads {} keys through its parts, {} were written up to op {op}, or other values",
                found.len(),
                model.len()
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
    let shard = |pool| {
        Shard::with(
            Store::new(seed, faults, pool),
            Manifest::new(PARTS_MAX),
            pool,
            SHAPE,
        )
    };
    let mut clean = shard(pool);
    for n in 1..=OPS {
        clean
            .apply(seed, n, &rows(seed, n, long))
            .expect("no crash");
    }
    content(&mut clean, seed, long, OPS)?;
    let steps = clean.store.steps;
    log.push(
        steps,
        LogEvent::Note("steps during compactions", clean.compacting.len() as u64),
    );
    let mut random = draw(seed, u64::MAX);
    let crash_at = clean.compacting[(random.next_u64() % clean.compacting.len() as u64) as usize];
    let mut crashed = shard(pool);
    crashed.store.crash_at = crash_at;
    let at = (1..=OPS)
        .find(|&n| crashed.apply(seed, n, &rows(seed, n, long)).is_err())
        .expect("the crash step is reached");
    let now = steps + crashed.store.steps;
    log.push(now, LogEvent::Note("crash at op", at));
    for fault in crashed.store.disk.faults() {
        log.push(now, LogEvent::Storage { node: 0, fault });
    }

    // Restart: the memtables and the compactions in progress are gone.
    let mut store = crashed.store;
    store.crash_at = u64::MAX;
    store.recover();
    let committed = store.committed.clone();
    let manifest = store
        .load(committed.manifest)
        .map_err(|(r, e)| fail(format!("block {} of the manifest: {e:?}", r.address)))?;
    log.push(now, LogEvent::Note("recovered op", committed.op));
    let mut shard = Shard::with(store, manifest, pool, SHAPE);
    blocks_held(&mut shard)?;
    content(&mut shard, seed, long, committed.op)?;
    // The compactions of the checkpoint op start after it, as they did.
    for tree in &mut shard.trees {
        tree.compact(committed.op, &mut shard.store.set, &shard.manifest)
            .expect("room");
    }
    for n in committed.op + 1..=OPS {
        shard
            .apply(seed, n, &rows(seed, n, long))
            .expect("no crash");
    }
    blocks_held(&mut shard)?;
    content(&mut shard, seed, long, OPS)?;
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
    let deepest = shard.manifest.parts().map(|p| p.level).max().unwrap_or(0);
    log.push(
        steps + shard.store.steps,
        LogEvent::Note("deepest level", u64::from(deepest)),
    );
    Ok(())
}

pub const SCENARIO: Scenario = Scenario {
    name: "compaction",
    pool: POOL,
    swarm: |seed| {
        let values = if seed.is_multiple_of(2) {
            "values up to 60,000 bytes"
        } else {
            "values up to 40 bytes"
        };
        format!("one replica, two trees, {values}, a crash with torn writes during a compaction")
    },
    run,
};
