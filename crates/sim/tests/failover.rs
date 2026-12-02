//! Gates of T2.2.14 on the simulator: invariants 8 and 9 of document 02. The
//! seed gates themselves are the `failover` scenario of the seed runner.

use granite_io::message_pool::MessagePool;
use granite_sim::failover::{FAILOVER, runs, violation};
use granite_sim::replica::{LoneFault, POOL, ids, run_plan};
use granite_sim::runner::Log;

/// A few seeds of every run of the scenario hold, and are not vacuous: in
/// some, the lone backup suspects the primary and votes, yet no view
/// changes; in every crash run, a later view accepts a write.
#[test]
fn a_few_seeds_of_every_failover_run_hold() {
    let pool = MessagePool::new(POOL);
    let (mut votes, mut slowest) = (0, 0);
    for seed in 0..16 {
        let (cluster, group) = ids(seed);
        for run in runs(seed) {
            let (replicas, faults, plan) = run;
            let mut log = Log::new(0);
            let outcome = run_plan(
                seed, replicas, cluster, group, faults, plan, &pool, &mut log,
            );
            assert_eq!(violation(&outcome, run), None, "seed {seed}, {faults:?}");
            let lone = faults.lone.expect("every run has one");
            if lone.fault == LoneFault::Crash {
                slowest = slowest.max(outcome.failover.expect("checked"));
            } else {
                votes += outcome.fired[lone.replica][1];
            }
            assert_eq!(pool.counters().in_use, 0);
        }
    }
    assert!(votes > 0, "some lone backup suspects the primary");
    assert!(slowest <= FAILOVER);
    eprintln!("slowest failover over 32 crash runs: {slowest} ns");
}

/// The seeds draw every kind of lone fault, for every backup.
#[test]
fn the_seeds_draw_every_fault_on_every_backup() {
    let mut seen = std::collections::BTreeSet::new();
    for seed in 0..200 {
        for (replicas, faults, _) in runs(seed) {
            let lone = faults.lone.expect("every run has one");
            let kind = match lone.fault {
                LoneFault::Slow(_) => 0,
                LoneFault::Pause => 1,
                LoneFault::Partition { inbound, outbound } => {
                    2 + u8::from(inbound) + 2 * u8::from(outbound)
                }
                LoneFault::Crash => {
                    assert_eq!(lone.replica, 0, "the primary of view 0 crashes");
                    continue;
                }
            };
            assert!((1..usize::from(replicas)).contains(&lone.replica));
            seen.insert((replicas, lone.replica, kind));
        }
    }
    // Kinds 0, 1, and partitions in (3), out (4) and both ways (5).
    assert_eq!(seen.len(), (2 + 4) * 5);
}
