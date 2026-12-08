//! Recovery after a crash (T2.2.5) under the simulator: the runs of
//! crate::replica, in which every crashed replica restarts from its disk
//! (document 02 section 5, "Recovery after crash"), with two faults more.
//!
//! - A damaged head: when the run's one damaged replica crashes, its WAL's
//!   head is damaged outside the storage faults' bound, as a torn or bit
//!   flipped write the crash left: the header ring's entry of its last op,
//!   which leaves its head uncertain, or that op's prepare, which leaves it
//!   certain with the slot faulty. On top come the WAL faults of the replica
//!   scenario (torn writes at each crash, bit flips, lost and misdirected
//!   writes, misdirected and failed reads), message faults, partitions and
//!   crashes.
//! - Every replica crashing at once, at a time drawn from the seed in the
//!   fault phase, with torn writes and message faults.
//!
//! Checked, besides what crate::replica checks (invariants 1 and 2, durable
//! views, recovery to status normal and complete, identical logs once the
//! faults stop, unless an op with no intact copy can gather no nack quorum
//! (`Outcome::stuck`), which blocks the view change by design, the complete logs holding every op committed, before the
//! crashes as after): every restart whose head document 01's recovery, run
//! by the checker on the disk just before, finds uncertain takes status
//! recovering_head.

use crate::replica::{self, Faults, ids, run, violation};
use crate::runner::{Event as LogEvent, Failure, Scenario};
use crate::storage;

/// The faults of the WAL scenario, and a damaged head at every other crash
/// of the damaged replica.
pub const HEAD: Faults = Faults {
    head_damage: 500_000,
    ..Faults::WAL_NETWORK_CRASHES
};

/// Every replica crashes at once, with torn writes and message faults; when
/// is drawn from the seed ([`crash_all`]).
pub const ALL: Faults = Faults {
    storage: storage::Faults {
        torn_writes: true,
        bit_flip: 0,
        misdirected_write: 0,
        lost_write: 0,
        misdirected_read: 0,
        read_error: 0,
        ..HEAD.storage
    },
    crash: 0,
    restart: true,
    ..Faults::MESSAGES
};

/// The time in the fault phase at which every replica of a seed's run
/// crashes: past the first ops, and early enough for more to follow.
pub fn crash_all(seed: u64) -> u64 {
    let ticks = replica::FAULT_TIME / replica::MILLISECOND;
    (ticks / 10 + seed % (ticks * 7 / 10)) * replica::MILLISECOND
}

/// The runs of a seed: groups of 3 and 5 with damaged heads, and groups of
/// 3 and 5 that crash at once.
pub fn runs(seed: u64) -> [(u8, Faults, &'static str); 4] {
    let all = Faults {
        crash_all: Some(crash_all(seed)),
        ..ALL
    };
    [
        (
            3,
            HEAD,
            "damaged heads, WAL faults, network faults and crashes",
        ),
        (
            5,
            HEAD,
            "damaged heads, WAL faults, network faults and crashes",
        ),
        (
            3,
            all,
            "every replica crashing at once, torn writes, message faults",
        ),
        (
            5,
            all,
            "every replica crashing at once, torn writes, message faults",
        ),
    ]
}

/// What the scenario checks of a run, besides [`violation`]: every restart
/// with an uncertain head took status recovering_head.
pub fn check(outcome: &replica::Outcome) -> Option<String> {
    let missed = outcome.missed_head_restarts;
    (missed > 0)
        .then(|| format!("{missed} restarts with an uncertain head skipped recovering_head"))
}

/// The liveness checks [`violation`] skipped in a run that would have
/// failed them, each with the reason it skipped: too few replicas live,
/// too few out of recovering_head, an op that blocks the view change by
/// design ([`replica::Outcome::stuck`]), one no repair can complete
/// ([`replica::Outcome::unrepairable`]), a replica that cannot sync
/// ([`replica::sync_without_quorum`]), or one whose fetch waits on a block
/// beyond repair ([`replica::Outcome::fetch_blocked`]).
pub fn exclusions(outcome: &replica::Outcome, faults: Faults) -> Vec<&'static str> {
    if !faults.active() {
        return Vec::new();
    }
    let quorum = outcome.executed.len() / 2 + 1;
    let unrecovered = outcome.recovered.is_none_or(|at| at > replica::RECOVERY);
    let incomplete = outcome.complete.is_none_or(|at| at > replica::COMPLETE);
    if !unrecovered && !incomplete {
        return Vec::new();
    }
    if outcome.live < quorum {
        return vec!["fewer than a quorum live"];
    }
    if outcome.certain < quorum {
        return vec!["fewer than a quorum out of recovering_head"];
    }
    let mut skipped = Vec::new();
    if unrecovered && outcome.stuck.is_some() {
        skipped.push("stuck");
    }
    if incomplete && outcome.unrepairable.is_some() {
        skipped.push("unrepairable");
    }
    if incomplete && replica::sync_without_quorum(outcome) {
        skipped.push("syncing with fewer than a replication quorum of peers live");
    }
    if incomplete && outcome.fetch_blocked {
        skipped.push("a fetching replica's block whose only intact copy is down");
    }
    skipped
}

/// Seeds of the recovery scenario's runs that [`exclusions`] lists, as
/// failures that name them, so that a seed range counts them; a seed with
/// none passes. It checks nothing more than [`SCENARIO`] does.
pub const EXCLUSIONS: Scenario = Scenario {
    name: "recovery-exclusions",
    pool: replica::POOL,
    swarm: SCENARIO.swarm,
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        let mut found = Vec::new();
        for (replicas, faults, name) in runs(seed) {
            log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
            let outcome = run(seed, replicas, cluster, group, faults, pool, log);
            if let Some(message) = violation(&outcome, faults).or_else(|| check(&outcome)) {
                found.push(format!("{replicas} replicas, {name}: violation: {message}"));
            }
            for skipped in exclusions(&outcome, faults) {
                found.push(format!("{replicas} replicas, {name}: excluded: {skipped}"));
            }
        }
        if found.is_empty() {
            return Ok(());
        }
        Err(Failure {
            checker: "recovery-exclusions: the liveness checks the recovery scenario skipped",
            message: found.join("; "),
        })
    },
};

const CHECKER: &str = "recovery: restarts recover their log, recovering_head exactly when the \
     head is uncertain, complete logs hold every committed op, and the checks of the replica \
     scenario";

pub const SCENARIO: Scenario = Scenario {
    name: "recovery",
    pool: replica::POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        format!(
            "cluster {cluster:#x}, group {group}; 3 and 5 replicas with damaged heads, WAL \
             faults, network faults and crashes, and 3 and 5 crashing at once at {} ms",
            crash_all(seed) / replica::MILLISECOND
        )
    },
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        for (replicas, faults, name) in runs(seed) {
            log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
            let outcome = run(seed, replicas, cluster, group, faults, pool, log);
            if let Some(message) = violation(&outcome, faults).or_else(|| check(&outcome)) {
                return Err(Failure {
                    checker: CHECKER,
                    message: format!("{replicas} replicas, {name}: {message}"),
                });
            }
        }
        Ok(())
    },
};
