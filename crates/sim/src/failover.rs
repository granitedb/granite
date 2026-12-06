//! The `failover` scenario: invariants 8 and 9 of document 02, on groups of
//! crate::replica with the data-center latency model (`Latency::DATA_CENTER`)
//! and no other fault.
//!
//! - Invariant 9: with exactly one backup slow, paused or partitioned (in,
//!   out or both ways) for a window of up to a second, no replica leaves
//!   status normal and the view stays 0. Quorum-gated suspicion is what
//!   holds it: the lone backup votes, but its vote alone moves no replica.
//!   The primary also executes every request, so the run is not vacuous.
//! - Invariant 8: the primary crashes under load, with a view-change quorum
//!   left, and the group executes a write prepared in a later view within
//!   [`FAILOVER`] of the crash ([`Outcome::failover`]). The budget is
//!   document 02 section 0's: at most 80 ms of suspicion with jitter, then
//!   the view change and the repair of the pipeline.
//!
//! Each seed runs groups of 3 and 5 for each invariant. Every check of
//! crate::replica holds in every run as well.

use granite_io::memory::SplitMix64;

use crate::replica::{
    self, Faults, Lone, LoneFault, MILLISECOND, Outcome, POOL, Plan, ids, run_plan,
};
use crate::runner::{Event as LogEvent, Failure, Scenario};

/// Invariant 8's bound, in virtual time.
pub const FAILOVER: u64 = 200 * MILLISECOND;

/// A seed's run: replicas, the fault and the plan.
pub type Run = (u8, Faults, Plan);

/// The runs of `seed`: one backup alone faulty in groups of 3 and 5, then
/// the primary crashing in groups of 3 and 5.
pub fn runs(seed: u64) -> [Run; 4] {
    let mut random = SplitMix64(seed ^ 0x4641_494c_4f56_4552);
    let mut draw = |lowest: u64, highest: u64| lowest + random.next_u64() % (highest - lowest + 1);
    let mut backup = |replicas: u8| {
        let n = u64::from(replicas);
        let replica = 1 + draw(0, n - 2) as usize;
        let fault = match draw(0, 4) {
            // 0.1 to 20 ms busy after each completion.
            0 => LoneFault::Slow(draw(1, 200) * MILLISECOND / 10),
            1 => LoneFault::Pause,
            2 => LoneFault::Partition {
                inbound: true,
                outbound: true,
            },
            3 => LoneFault::Partition {
                inbound: true,
                outbound: false,
            },
            _ => LoneFault::Partition {
                inbound: false,
                outbound: true,
            },
        };
        let lone = Lone {
            replica,
            fault,
            at: draw(1, 400) * MILLISECOND,
            length: draw(1, 1_000) * MILLISECOND,
        };
        let plan = Plan {
            // Taken in about 1.3 s at the load's rate, with what busy
            // refuses retried, so all are executed within the run.
            requests: 600,
            burst_every: 16,
            duration: 2_000 * MILLISECOND,
            release: None,
            reads: true,
            corrupt: None,
            lag: None,
            sync_crash: 0,
            liar: None,
        };
        let faults = Faults {
            lone: Some(lone),
            ..Faults::NONE
        };
        (replicas, faults, plan)
    };
    let quiet = [backup(3), backup(5)];
    let mut crash = |replicas: u8| {
        let at = draw(20, 400) * MILLISECOND;
        let lone = Lone {
            replica: 0,
            fault: LoneFault::Crash,
            at,
            length: 0,
        };
        let plan = Plan {
            requests: 3_000,
            burst_every: 2,
            duration: at + 2 * FAILOVER,
            release: None,
            reads: true,
            corrupt: None,
            lag: None,
            sync_crash: 0,
            liar: None,
        };
        let faults = Faults {
            lone: Some(lone),
            ..Faults::NONE
        };
        (replicas, faults, plan)
    };
    [quiet[0], quiet[1], crash(3), crash(5)]
}

/// The checker's verdict on a run: `None` if it holds.
pub fn violation(outcome: &Outcome, (_, faults, plan): Run) -> Option<String> {
    if let Some(message) = replica::violation(outcome, faults) {
        return Some(message);
    }
    let lone = faults.lone.expect("every run has one");
    if lone.fault == LoneFault::Crash {
        return match outcome.failover {
            Some(at) if at <= FAILOVER => None,
            Some(at) => Some(format!(
                "invariant 8: the group accepted a write {} µs after the primary crashed",
                at / 1_000
            )),
            None => Some(String::from(
                "invariant 8: the group accepted no write after the primary crashed",
            )),
        };
    }
    if let Some((r, at)) = outcome.left_normal {
        return Some(format!(
            "invariant 9: replica {r} left status normal at {at} ns, with only {lone:?}"
        ));
    }
    if outcome.view_max > 0 {
        return Some(format!(
            "invariant 9: view {} with only {lone:?}",
            outcome.view_max
        ));
    }
    let executed = outcome.executed[0].len() as u64;
    (executed != plan.requests).then(|| {
        format!(
            "the primary executed {executed} of {} requests with only {lone:?}",
            plan.requests
        )
    })
}

pub const SCENARIO: Scenario = Scenario {
    name: "failover",
    pool: POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        let runs = runs(seed).map(|(replicas, faults, _)| (replicas, faults.lone));
        format!("cluster {cluster:#x}, group {group}; {runs:?}")
    },
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        for run in runs(seed) {
            let (replicas, faults, plan) = run;
            log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
            let outcome = run_plan(seed, replicas, cluster, group, faults, plan, pool, log);
            if let Some(message) = violation(&outcome, run) {
                let crash = faults.lone.is_some_and(|l| l.fault == LoneFault::Crash);
                return Err(Failure {
                    checker: if crash {
                        "failover: invariant 8"
                    } else {
                        "failover: invariant 9"
                    },
                    message: format!("{replicas} replicas: {message}"),
                });
            }
        }
        Ok(())
    },
};
