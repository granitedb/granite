//! Checkpoint and replay on a simulated disk (T1.2.6): the `checkpoint`
//! scenario of the seed runner, which crashes a [`Shard`] at an I/O
//! boundary and recovers it from its data file alone.
//!
//! Each op goes through the log: its prepare is appended and durable, which
//! acknowledges it, then it is applied to the compacting trees of the
//! `compaction` scenario's shape, with a checkpoint every [`CHECKPOINT`]
//! ops that writes the manifest's log and the free set, fsyncs, and commits
//! the superblock. Each seed runs once without a crash to count its steps,
//! then again with a crash at a step drawn from the seed: half the seeds
//! draw among every step (any I/O boundary: the log, the flushes and
//! compactions, growth, the checkpoint), half among the checkpoint's.
//! Torn writes tear what is in flight, and latency reorders completions.
//! Seeds of [`WRAPS`] run long enough for the log to wrap.
//!
//! Recovery opens the superblock, reads the free set and the manifest it
//! names, recovers the log and replays every op after the checkpoint from
//! it. The checker: the log holds every acknowledged op; every block the
//! free set holds is a block of a live part, the manifest's log or the free
//! set's encoding, and every part's blocks are held; reading every key of
//! every tree gives the reference model of the ops up to the log's head;
//! and after running the rest of the ops, every key again, and the parts,
//! the manifest's root and the free set equal the run without a crash.
//!
//! Injected bug (`bench/results/t1-2-6-bugs/superblock-first.patch`): a
//! checkpoint that commits the superblock before its blocks are durable.

use std::collections::BTreeMap;

use granite_io::message_pool::MessagePool;
use granite_lsm::manifest::Manifest;

use crate::compaction::{KEYS, SHAPE, rows};
use crate::flush::{Reader, Shard, TREES, blocks_held};
use crate::manifest::{PARTS_MAX, Store, draw};
use crate::runner::{Event as LogEvent, Failure, Log, POOL, Scenario};
use crate::storage::{Faults, MILLION};

pub const CHECKPOINT: u64 = SHAPE.checkpoint;
/// Ops of a seed, each a checkpoint op, so that the free set holds no
/// released block at the end; seeds whose remainder by 8 is [`WRAPS`] run
/// [`LONG`], past the log's 1,024 slots, with short values.
pub const OPS: u64 = 320;
pub const LONG: u64 = 1_104;
pub const WRAPS: u64 = 7;

/// The ops of `seed`.
pub fn ops(seed: u64) -> u64 {
    if seed % 8 == WRAPS { LONG } else { OPS }
}

fn fail(message: String) -> Failure {
    Failure {
        checker: "checkpoint",
        message,
    }
}

/// Checks that reading every key of every tree gives the newest value the
/// ops up to `op` wrote to it, or none.
fn every_key(shard: &mut Shard, seed: u64, long: bool, op: u64) -> Result<(), Failure> {
    let mut models = vec![BTreeMap::new(); TREES as usize];
    for n in 1..=op {
        for (t, key, value) in rows(seed, n, long) {
            models[t].insert(key, value);
        }
    }
    let mut reader = Reader::default();
    for (t, model) in models.iter().enumerate() {
        for k in 0..KEYS {
            let key = k.to_be_bytes();
            let found = reader.get(shard, t, &key);
            if found != model.get(&key[..]).map(Vec::as_slice) {
                return Err(fail(format!(
                    "key {k} of tree {t} reads {:?} bytes, the ops up to {op} wrote {:?}",
                    found.map(<[u8]>::len),
                    model.get(&key[..]).map(Vec::len)
                )));
            }
        }
    }
    Ok(())
}

/// The faults of a seed: torn writes at the crash, and latency, which
/// reorders completions.
pub const FAULTS: Faults = Faults {
    torn_writes: true,
    latency: MILLION / 10,
    latency_max: 1_000_000,
    bit_flip: 0,
    misdirected_write: 0,
    lost_write: 0,
    misdirected_read: 0,
    read_error: 0,
};

/// A shard of seed `seed` on a fresh disk.
pub fn shard(seed: u64, pool: &MessagePool) -> Shard<'_> {
    Shard::with(
        Store::new(seed, FAULTS, pool),
        Manifest::new(PARTS_MAX),
        pool,
        SHAPE,
    )
}

/// The run of seed `seed` without a crash.
pub fn clean(seed: u64, pool: &MessagePool) -> Shard<'_> {
    let long = seed.is_multiple_of(2);
    let mut clean = shard(seed, pool);
    for n in 1..=ops(seed) {
        clean
            .submit(seed, n, &rows(seed, n, long))
            .expect("no crash");
    }
    clean
}

/// Runs seed `seed` up to the crash at step `crash_at`, and returns the
/// crashed shard and the last op acknowledged.
pub fn crash(seed: u64, crash_at: u64, pool: &MessagePool) -> (Shard<'_>, u64) {
    let long = seed.is_multiple_of(2);
    let mut crashed = shard(seed, pool);
    crashed.store.crash_at = crash_at;
    let mut acknowledged = 0;
    for n in 1..=ops(seed) {
        let rows = rows(seed, n, long);
        if crashed.prepare(n, &rows).is_err() {
            break;
        }
        acknowledged = n;
        if crashed.apply(seed, n, &rows).is_err() {
            break;
        }
    }
    (crashed, acknowledged)
}

/// Restarts a crashed shard from its data file alone: recovers the store,
/// loads the manifest, checks the blocks held, and returns the shard with
/// empty memtables and the log's head.
pub fn reopen<'a>(crashed: Shard<'a>, pool: &'a MessagePool) -> Result<(Shard<'a>, u64), Failure> {
    let mut store = crashed.store;
    store.crash_at = u64::MAX;
    store.crashed = None;
    let head = store.recover();
    let manifest = store
        .load(store.committed.manifest)
        .map_err(|(r, e)| fail(format!("block {} of the manifest: {e:?}", r.address)))?;
    let mut shard = Shard::with(store, manifest, pool, SHAPE);
    blocks_held(&mut shard)?;
    Ok((shard, head))
}

/// Runs one seed: see the module's documentation. Logs the crash's site,
/// an index of [`crate::manifest::SITES`], as the note "crash site".
pub fn run(seed: u64, log: &mut Log, pool: &MessagePool) -> Result<(), Failure> {
    run_at(seed, None, log, pool)
}

/// Runs seed `seed` with the crash at step `crash_at` of the run, or at
/// the step the seed draws.
pub fn run_at(
    seed: u64,
    crash_at: Option<u64>,
    log: &mut Log,
    pool: &MessagePool,
) -> Result<(), Failure> {
    let long = seed.is_multiple_of(2);
    let ops = ops(seed);
    let clean = clean(seed, pool);
    let steps = clean.store.steps;
    let mut random = draw(seed, u64::MAX);
    let crash_at = crash_at.unwrap_or_else(|| {
        if random.next_u64().is_multiple_of(2) {
            1 + random.next_u64() % steps
        } else {
            let during = &clean.store.checkpointing;
            during[(random.next_u64() % during.len() as u64) as usize]
        }
    });
    let (mut crashed, acknowledged) = crash(seed, crash_at, pool);
    let site = crashed.store.crashed.expect("the crash step is reached");
    let now = steps + crashed.store.steps;
    log.push(now, LogEvent::Note("acknowledged op", acknowledged));
    log.push(now, LogEvent::Note("crash site", site as u64));
    for fault in crashed.store.disk.faults() {
        log.push(now, LogEvent::Storage { node: 0, fault });
    }
    let (mut shard, head) = reopen(crashed, pool)?;
    log.push(
        now,
        LogEvent::Note("recovered op", shard.store.committed.op),
    );
    log.push(now, LogEvent::Note("log head", head));
    if head < acknowledged {
        return Err(fail(format!(
            "the log's head is op {head}, op {acknowledged} was acknowledged"
        )));
    }
    shard.replay(seed, head).expect("no crash");
    every_key(&mut shard, seed, long, head)?;
    for n in head + 1..=ops {
        shard
            .submit(seed, n, &rows(seed, n, long))
            .expect("no crash");
    }
    blocks_held(&mut shard)?;
    every_key(&mut shard, seed, long, ops)?;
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
    Ok(())
}

pub const SCENARIO: Scenario = Scenario {
    name: "checkpoint",
    pool: POOL,
    swarm: |seed| {
        let values = if seed % 8 == WRAPS {
            "1,104 ops, the log wraps, values up to 40 bytes"
        } else if seed.is_multiple_of(2) {
            "320 ops, values up to 60,000 bytes"
        } else {
            "320 ops, values up to 40 bytes"
        };
        format!(
            "one replica, two compacting trees through the log, {values}, latency, a crash with torn writes at {}",
            if draw(seed, u64::MAX).next_u64().is_multiple_of(2) {
                "any step"
            } else {
                "a checkpoint step"
            }
        )
    },
    run,
};
