//! Clock faults (T2.2.8): groups run as in crate::replica, with every
//! node's wall clock skewed by up to [`OFFSET_MAX`] from the start, drifting
//! by up to [`DRIFT_MAX`], and stepping by up to [`STEP_MAX`] either way
//! during the fault phase, together with message faults, or with network
//! faults and crashes. A step past the clock tolerance puts a clock outside
//! the interval the others agree on, so a primary steps down; a smaller step
//! back makes a primary's clock read below the timestamps it assigned.
//!
//! The checker is that of crate::replica, with invariant 5: each replica
//! executes ops whose timestamps leave room for every event of the op
//! before (an assertion in the replica and in its state machine), across
//! view changes.

use crate::replica::{self, ClockFaults, Faults, MILLISECOND, ids, run, violation};
use crate::runner::{Event as LogEvent, Failure, Scenario};

/// Largest first offset of a wall clock from true time.
pub const OFFSET_MAX: i64 = 2 * MILLISECOND as i64;
/// Largest drift, in nanoseconds per second: 200 ppm.
pub const DRIFT_MAX: i64 = 200_000;
/// Largest step of a wall clock, either way: most steps put it outside
/// the clock tolerance of 10 ms.
pub const STEP_MAX: i64 = 50 * MILLISECOND as i64;

/// Every node's clock skewed, drifting, and stepping about twice a second.
pub const CLOCKS: ClockFaults = ClockFaults {
    nodes: u8::MAX,
    offset: (-OFFSET_MAX, OFFSET_MAX),
    drift: DRIFT_MAX,
    step: 2_000,
    step_max: STEP_MAX,
};

/// The runs of a seed.
pub const RUNS: [(u8, Faults, &str); 3] = [
    (
        3,
        Faults {
            clock: CLOCKS,
            ..Faults::MESSAGES
        },
        "clock and message faults",
    ),
    (
        3,
        Faults {
            clock: CLOCKS,
            ..Faults::NETWORK_CRASHES
        },
        "clock faults, network faults and crashes",
    ),
    (
        5,
        Faults {
            clock: CLOCKS,
            ..Faults::NETWORK_CRASHES
        },
        "clock faults, network faults and crashes",
    ),
];

const CHECKER: &str = "clock: invariant 5 under clock faults, with the replica scenario's checks \
     (invariants 1, 2, 3 and 6, durable views, recovery, complete logs)";

pub const SCENARIO: Scenario = Scenario {
    name: "clock",
    pool: replica::POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        format!(
            "cluster {cluster:#x}, group {group}; clocks skewed, drifting and stepping, \
             with 3 replicas and message faults, and 3 and 5 with network faults and crashes"
        )
    },
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        for (replicas, faults, name) in RUNS {
            log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
            let outcome = run(seed, replicas, cluster, group, faults, pool, log);
            if let Some(message) = violation(&outcome, faults) {
                return Err(Failure {
                    checker: CHECKER,
                    message: format!("{replicas} replicas, {name}: {message}"),
                });
            }
        }
        Ok(())
    },
};
