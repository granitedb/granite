//! Gates of T2.2.1, T2.2.2 and T2.2.4 on the simulator. The seed gates themselves
//! are the `replica` scenario of the seed runner.

use granite_io::message_pool::MessagePool;
use granite_sim::replica::{
    FAULT_REQUESTS, Faults, MILLISECOND, POOL, Plan, REQUESTS, ids, run, run_plan, violation,
};
use granite_sim::runner::Log;

/// Timeout firing times are a function of the seed and of (group,
/// replica) only.
#[test]
fn the_same_seed_gives_the_same_firing_times() {
    let pool = MessagePool::new(POOL);
    let none = Faults::NONE;
    for seed in 0..8 {
        let (cluster, group) = ids(seed);
        for replicas in [3, 5] {
            let a = run(
                seed,
                replicas,
                cluster,
                group,
                none,
                &pool,
                &mut Log::new(0),
            );
            let b = run(
                seed,
                replicas,
                cluster,
                group,
                none,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(violation(&a, none), None);
            assert_eq!(a, b, "seed {seed}");
            // The cluster id is in every message, but not in any timeout.
            let other = run(
                seed,
                replicas,
                cluster ^ 1,
                group,
                none,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(other.firings, a.firings, "seed {seed}");
            // The group is in the jitter, so the backups' suspicion
            // deadlines move, though none fires.
            let moved = run(
                seed,
                replicas,
                cluster,
                group ^ 1,
                none,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(moved.fired, a.fired);
            assert_ne!(moved.firings, a.firings, "seed {seed}");
            assert_eq!(pool.counters().in_use, 0);
        }
    }
}

/// The load fills the pipeline, and the primary refuses what overflows its
/// queue, in every run with no faults.
#[test]
fn the_load_fills_the_pipeline_and_overflows_the_queue() {
    let pool = MessagePool::new(POOL);
    for seed in 0..8 {
        let (cluster, group) = ids(seed);
        let outcome = run(
            seed,
            3,
            cluster,
            group,
            Faults::NONE,
            &pool,
            &mut Log::new(0),
        );
        assert_eq!(violation(&outcome, Faults::NONE), None);
        assert_eq!(outcome.pipeline_max, 8, "seed {seed}");
        assert!(outcome.busy > 0, "seed {seed}");
        assert_eq!(outcome.requests, REQUESTS);
    }
}

/// With one backup of three or of five cut off, the others still commit
/// every request; with every backup of three cut off, the primary executes
/// nothing. The primary's assertions check, at each execution and reply,
/// that a replication quorum holds the op.
#[test]
fn the_primary_executes_only_what_a_replication_quorum_holds() {
    let pool = MessagePool::new(POOL);
    for seed in 0..8 {
        let (cluster, group) = ids(seed);
        for (replicas, cut_off) in [(3, 0b100), (5, 0b10000), (3, 0b110)] {
            let faults = Faults {
                cut_off,
                ..Faults::NONE
            };
            let outcome = run(
                seed,
                replicas,
                cluster,
                group,
                faults,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(violation(&outcome, faults), None);
            for (r, executed) in outcome.executed.iter().enumerate() {
                let expected = if cut_off & 1 << r != 0 || cut_off == 0b110 {
                    0
                } else {
                    REQUESTS as usize
                };
                assert_eq!(executed.len(), expected, "seed {seed}, replica {r}");
            }
            assert_eq!(pool.counters().in_use, 0);
        }
    }
}

/// A short run of every configuration of the `replica` scenario, so that
/// `cargo test` covers what the seed gate runs at length.
#[test]
fn a_few_seeds_of_every_configuration_hold() {
    let pool = MessagePool::new(POOL);
    let mut crashes = 0;
    for seed in 0..8 {
        let (cluster, group) = ids(seed);
        for (replicas, faults, name) in granite_sim::replica::RUNS {
            let outcome = run(
                seed,
                replicas,
                cluster,
                group,
                faults,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(violation(&outcome, faults), None, "seed {seed}, {name}");
            crashes += outcome.crashed.len();
            assert_eq!(pool.counters().in_use, 0);
        }
    }
    assert!(crashes > 0, "the crash runs crash");
}

/// Under message faults the primary still executes every request: it sends
/// each prepare again on its heartbeat until a replication quorum holds it.
/// These seeds have no view change, so replica 0 stays the primary.
#[test]
fn lost_prepares_are_sent_again() {
    let pool = MessagePool::new(POOL);
    for seed in 0..8 {
        let (cluster, group) = ids(seed);
        let faults = Faults::MESSAGES;
        let outcome = run(seed, 3, cluster, group, faults, &pool, &mut Log::new(0));
        assert_eq!(violation(&outcome, faults), None);
        assert_eq!(outcome.requests, FAULT_REQUESTS);
        assert_eq!(
            outcome.executed[0].len() as u64,
            FAULT_REQUESTS,
            "seed {seed}"
        );
    }
}

/// The latency gate of T2.2.4: with replica 2 of 3 cut off while some 900
/// ops commit, then let in to repair its whole log from its peers, the
/// commit latency p99 at the primary over the ops prepared after it is let
/// in rises by under 10% over the same seeds with replica 2 kept out, in
/// the simulator's latency model (`Latency::DATA_CENTER`).
#[test]
fn repairing_a_whole_wal_costs_the_commit_path_under_ten_percent() {
    const SEEDS: u64 = 16;
    let release = 600 * MILLISECOND;
    let pool = MessagePool::new(POOL);
    let faults = Faults {
        cut_off: 0b100,
        ..Faults::NONE
    };
    let mut latencies = [Vec::new(), Vec::new()];
    let mut repaired = 0;
    for seed in 0..SEEDS {
        let (cluster, group) = ids(seed);
        for (k, release) in [None, Some(release)].into_iter().enumerate() {
            let plan = Plan {
                requests: 1_300,
                burst_every: 8,
                duration: 1_500 * MILLISECOND,
                release,
                reads: true,
                corrupt: None,
                lag: None,
                sync_crash: 0,
                liar: None,
            };
            let mut log = Log::new(0);
            let outcome = run_plan(seed, 3, cluster, group, faults, plan, &pool, &mut log);
            assert_eq!(violation(&outcome, faults), None, "seed {seed}");
            assert_eq!(outcome.requests, 1_300, "seed {seed}");
            let caught_up = outcome.executed[2].len() as u64;
            assert_eq!(caught_up, if k == 0 { 0 } else { 1_300 }, "seed {seed}");
            if k == 1 {
                repaired += outcome.repaired;
            }
            let after = outcome
                .commit_latencies
                .iter()
                .filter(|(at, _)| *at >= 600 * MILLISECOND);
            latencies[k].extend(after.map(|&(_, latency)| latency));
        }
    }
    let p99 = |v: &mut Vec<u64>| {
        v.sort_unstable();
        v[(v.len() * 99).div_ceil(100) - 1]
    };
    let (out, repairing) = (p99(&mut latencies[0]), p99(&mut latencies[1]));
    eprintln!(
        "commit latency p99 over {} and {} ops: {out} ns with replica 2 out, {repairing} ns \
         while it repairs ({repaired} prepares repaired over {SEEDS} seeds)",
        latencies[0].len(),
        latencies[1].len()
    );
    assert!(repaired >= SEEDS * 800, "replica 2 repairs most of its log");
    assert!(
        repairing * 10 < out * 11,
        "p99 {repairing} ns while repairing, {out} ns without"
    );
}
