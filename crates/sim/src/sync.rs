//! Checkpoints and state sync (T2.2.7) under the simulator: the runs of
//! crate::replica with a replica partitioned from the start until the
//! others have executed [`LAG_UNTIL`] ops, more than their WALs hold
//! (document 01, `wal_slot_count`), so that it can catch up only by state
//! sync; or until the faults stop, if the others get no further. Every
//! replica checkpoints at each multiple of `checkpoint_interval_ops`; the
//! state machines write grid blocks, and each checkpoint writes a root
//! block that holds the whole state.
//!
//! Every fault is on: message faults, connection resets, symmetric and
//! asymmetric partitions, process crashes at I/O boundaries with restarts,
//! and storage faults on the grid and the WAL zones both (bit flips, lost
//! and misdirected writes, misdirected and failed reads, torn writes at a
//! crash), within the bound of crate::storage. In [`CRASH`] the lagging
//! replica also crashes, at random ticks while it syncs, up to
//! `SYNC_CRASHES` times, and once at a seed-drawn write or fsync of the
//! superblock update that adopts a checkpoint, before or after its commit
//! point; it restarts each time.
//!
//! Checked, besides what crate::replica and crate::grid_repair check:
//! - Storage convergence (document 06): each time a replica takes or syncs
//!   to a checkpoint, its superblock roots and every block the state names
//!   are compared with those of the first replica to reach that checkpoint,
//!   byte for byte, except blocks an injected fault damaged.
//! - The ops each replica executed agree, a synced replica's included: its
//!   state, restored from the checkpoint's root block, holds the digests of
//!   every op before it.
//! - When the others passed the WALs before the faults stopped and the logs
//!   are then complete, the lagging replica synced, and took the checkpoint
//!   after the one it synced to, or synced to that one: its grid then
//!   matched the others'.

use crate::recovery::exclusions;
use crate::replica::{self, FAULT_DURATION, Faults, Outcome, Plan, ids, run_plan, violation};
use crate::runner::{Event as LogEvent, Failure, Scenario};
use crate::storage;
use granite_base::constants::FORMAT;

/// The lagging replica is let back once another replica executed this op:
/// two hundred ops past what a WAL holds.
pub const LAG_UNTIL: u64 = FORMAT.wal_slot_count + 200;
/// Requests in a run: past the second checkpoint.
pub const REQUESTS: u64 = 2 * FORMAT.checkpoint_interval_ops + 200;

/// Every storage fault, on the grid and the WAL.
const STORAGE: storage::Faults = storage::Faults {
    torn_writes: true,
    bit_flip: 5_000,
    misdirected_write: 5_000,
    lost_write: 5_000,
    misdirected_read: 5_000,
    read_error: 5_000,
    latency: 0,
    latency_max: 0,
};

/// Every fault.
pub const FAULTS: Faults = Faults {
    storage: STORAGE,
    grid: true,
    grid_and_wal: true,
    ..Faults::WAL_NETWORK_CRASHES
};

/// Chance per tick, in millionths, that the syncing replica crashes in
/// [`CRASH`].
pub const SYNC_CRASH: u32 = 50_000;

/// The plan of a run of `replicas` replicas: the last one lags.
pub fn plan(replicas: u8, sync_crash: u32) -> Plan {
    Plan {
        requests: REQUESTS,
        burst_every: 2,
        duration: FAULT_DURATION,
        lag: Some((usize::from(replicas) - 1, LAG_UNTIL)),
        sync_crash,
        ..Plan::of(FAULTS)
    }
}

/// The verdict on a run of `replicas` replicas: crate::replica's, then
/// whether the lagging replica synced and reached the checkpoint after.
pub fn verdict(outcome: &Outcome, replicas: u8) -> Option<String> {
    if let Some(violation) = violation(outcome, FAULTS) {
        return Some(violation);
    }
    let r = usize::from(replicas) - 1;
    let next = 2 * FORMAT.checkpoint_interval_ops;
    // Once the others had executed past the WALs before the faults stopped,
    // and the logs were then complete with the lagging replica alive.
    let live = outcome.lagged_past && outcome.complete.is_some() && outcome.up[r];
    if !live {
        return None;
    }
    if outcome.adopted == 0 {
        return Some(format!(
            "replica {r} lagged past the WALs and never adopted a checkpoint"
        ));
    }
    (outcome.checkpoint_ops[r] < next).then(|| {
        format!(
            "replica {r} ended at checkpoint {}, short of {next}",
            outcome.checkpoint_ops[r]
        )
    })
}

/// The runs of a seed, with `sync_crash`.
fn runs(
    seed: u64,
    sync_crash: u32,
    log: &mut crate::runner::Log,
    pool: &granite_io::message_pool::MessagePool,
) -> Result<(), Failure> {
    let (cluster, group) = ids(seed);
    for replicas in [3, 5] {
        log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
        let plan = plan(replicas, sync_crash);
        let outcome = run_plan(seed, replicas, cluster, group, FAULTS, plan, pool, log);
        if let Some(message) = verdict(&outcome, replicas) {
            return Err(Failure {
                checker: CHECKER,
                message: format!("{replicas} replicas: {message}"),
            });
        }
    }
    Ok(())
}

const CHECKER: &str = "sync: a replica that lags past the WALs syncs, storage convergence at \
     every checkpoint, and the checks of the replica and grid scenarios";

pub const SCENARIO: Scenario = Scenario {
    name: "sync",
    pool: 2 * replica::POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        format!(
            "cluster {cluster:#x}, group {group}; 3 and 5 replicas, the last one partitioned \
             until the others pass the WAL, with every fault"
        )
    },
    run: |seed, log, pool| runs(seed, 0, log, pool),
};

pub const CRASH: Scenario = Scenario {
    name: "sync-crash",
    pool: 2 * replica::POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        format!(
            "cluster {cluster:#x}, group {group}; 3 and 5 replicas, the last one partitioned \
             until the others pass the WAL and crashing while it syncs, with every fault"
        )
    },
    run: |seed, log, pool| runs(seed, SYNC_CRASH, log, pool),
};

/// Seeds of the sync scenarios' runs whose liveness checks were skipped, as
/// failures that name the reason (`crate::recovery::exclusions`), so that a
/// seed range counts them; and those whose lagging replica never adopted a
/// checkpoint, or in [`CRASH`] adopted one and never crashed while it
/// synced, or crashed while it synced, by phase. A seed with none passes. It checks nothing more than
/// [`SCENARIO`] and [`CRASH`] do.
pub const EXCLUSIONS: Scenario = Scenario {
    name: "sync-exclusions",
    pool: 2 * replica::POOL,
    swarm: |seed| {
        format!(
            "{}; and with crashes while it syncs",
            (SCENARIO.swarm)(seed)
        )
    },
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        let mut found = Vec::new();
        for (name, sync_crash) in [("sync", 0), ("sync-crash", SYNC_CRASH)] {
            for replicas in [3, 5] {
                log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
                let plan = plan(replicas, sync_crash);
                let outcome = run_plan(seed, replicas, cluster, group, FAULTS, plan, pool, log);
                if let Some(message) = verdict(&outcome, replicas) {
                    found.push(format!("{name}, {replicas} replicas: violation: {message}"));
                }
                for skipped in exclusions(&outcome, FAULTS) {
                    found.push(format!("{name}, {replicas} replicas: excluded: {skipped}"));
                }
                let unread = outcome.unread.is_some() && outcome.unread_excused;
                let damaged = outcome.grid_damaged.is_some() && outcome.damaged_excused;
                if unread || damaged {
                    let skipped = "a block whose only intact copy is down";
                    found.push(format!("{name}, {replicas} replicas: excluded: {skipped}"));
                }
                // What the runs exercised: the others are counted from these.
                if outcome.adopted == 0 {
                    found.push(format!("{name}, {replicas} replicas: note: never synced"));
                } else if sync_crash > 0 && outcome.sync_crashes == 0 {
                    found.push(format!(
                        "{name}, {replicas} replicas: note: synced, no crash"
                    ));
                }
                if let Some((durable, after)) = outcome.adopt_crash {
                    let half = if durable { "after" } else { "before" };
                    found.push(format!(
                        "{name}, {replicas} replicas: note: adopting crash {half} the commit \
                         point, then {after:?}"
                    ));
                }
                if outcome.adopt_missed > 0 {
                    let note = "adopting crash armed, the sync went past adopting first";
                    found.push(format!("{name}, {replicas} replicas: note: {note}"));
                }
                if outcome.adopt_early > 0 {
                    let note = "adopting crash armed, a crash came before the adoption";
                    found.push(format!("{name}, {replicas} replicas: note: {note}"));
                }
                if outcome.sync_crashes > 0 {
                    let [asking, adopting, fetching] = outcome.sync_crash_phases;
                    found.push(format!(
                        "{name}, {replicas} replicas: note: crashes while syncing: asking \
                         {asking}, adopting {adopting}, fetching {fetching}"
                    ));
                }
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        Err(Failure {
            checker: "sync-exclusions: the liveness checks the sync scenarios skipped",
            message: found.join("; "),
        })
    },
};
