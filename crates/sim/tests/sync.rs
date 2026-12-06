//! Gates of T2.2.7 on the simulator. The seed gates themselves are the
//! `sync` and `sync-crash` scenarios of the seed runner.

use granite_base::constants::FORMAT;
use granite_io::message_pool::MessagePool;
use granite_sim::replica::{Faults, MILLISECOND, Outcome, POOL, Plan, ids, run_plan};
use granite_sim::runner::{Log, Scenario};
use granite_sim::sync::{self, REQUESTS};

const INTERVAL: u64 = FORMAT.checkpoint_interval_ops;

/// Replica 2 of 3 does not run until the others have executed more ops than
/// a WAL holds: at `release`, or never.
fn behind(release: Option<u64>) -> (Faults, Plan) {
    let faults = Faults {
        cut_off: 0b100,
        grid: true,
        ..Faults::NONE
    };
    let plan = Plan {
        requests: REQUESTS,
        burst_every: 8,
        duration: 2_500 * MILLISECOND,
        release,
        ..Plan::of(faults)
    };
    (faults, plan)
}

/// When the others have executed past the WAL, and past the first
/// checkpoint, but not yet the second, at the load of [`behind`].
const RELEASE: u64 = 900 * MILLISECOND;

fn run(seed: u64, replicas: u8, faults: Faults, plan: Plan, pool: &MessagePool) -> Outcome {
    let (cluster, group) = ids(seed);
    let o = run_plan(
        seed,
        replicas,
        cluster,
        group,
        faults,
        plan,
        pool,
        &mut Log::new(0),
    );
    eprintln!(
        "DEBUG seed {seed} n {replicas}: adopted {} syncs {} converged {} checkpoints {:?} executed {:?} answers {} requests {} lag_ended {:?} broken {:?} incomplete {:?}",
        o.adopted,
        o.syncs,
        o.converged,
        o.checkpoint_ops,
        o.executed.iter().map(Vec::len).collect::<Vec<_>>(),
        o.sync_answers,
        o.requests,
        o.lag_ended,
        o.broken,
        o.incomplete
    );
    o
}

/// With no fault, the replica let in syncs to a checkpoint its peers took,
/// then takes the next one with them; every replica takes every
/// checkpoint at the same op, and their grids and superblock roots agree
/// at each one (storage convergence), and every replica executed the same
/// ops.
#[test]
fn a_replica_behind_the_wals_syncs_and_takes_the_next_checkpoint() {
    let pool = MessagePool::new(2 * POOL);
    for seed in 0..4 {
        let (faults, plan) = behind(Some(RELEASE));
        let outcome = run(seed, 3, faults, plan, &pool);
        assert_eq!(
            (&outcome.broken, &outcome.lost),
            (&None, &None),
            "seed {seed}"
        );
        assert_eq!((outcome.adopted, outcome.syncs), (1, 1), "seed {seed}");
        assert_eq!(outcome.requests, REQUESTS, "seed {seed}");
        for executed in &outcome.executed {
            assert_eq!(executed, &outcome.executed[0], "seed {seed}");
        }
        assert_eq!(outcome.executed[0].len() as u64, REQUESTS, "seed {seed}");
        assert_eq!(outcome.checkpoint_ops, [2 * INTERVAL; 3], "seed {seed}");
        // Two checkpoints of the two that ran, the one replica 2 synced to
        // and the one after.
        assert_eq!(outcome.converged, 6, "seed {seed}");
        assert!(
            outcome.grid_damaged.is_none() && outcome.unread.is_none(),
            "seed {seed}"
        );
    }
}

/// A lying peer names a checkpoint one interval past its own. In a group
/// of 3 the replica let in never adopts it, nor the true one, which only
/// one other replica names; in a group of 5 the three honest peers are a
/// replication quorum, and it adopts theirs.
#[test]
fn a_single_lying_peer_never_has_its_checkpoint_adopted() {
    let pool = MessagePool::new(2 * POOL);
    for seed in 0..2 {
        let (faults, plan) = behind(Some(RELEASE));
        let outcome = run(
            seed,
            3,
            faults,
            Plan {
                liar: Some(1),
                ..plan
            },
            &pool,
        );
        assert_eq!(outcome.broken, None, "seed {seed}");
        assert!(outcome.sync_answers > 0, "seed {seed}: it asked");
        assert_eq!(outcome.adopted, 0, "seed {seed}");
        // It may have taken the first prepares, which reached it before it
        // ran, but never a checkpoint.
        assert_eq!(outcome.checkpoint_ops[2], 0, "seed {seed}");
        assert!(outcome.executed[2].len() < INTERVAL as usize, "seed {seed}");

        let faults = Faults {
            cut_off: 0b10000,
            ..faults
        };
        let outcome = run(
            seed,
            5,
            faults,
            Plan {
                liar: Some(1),
                ..plan
            },
            &pool,
        );
        assert_eq!(outcome.broken, None, "seed {seed}");
        assert_eq!(outcome.adopted, 1, "seed {seed}");
        assert_eq!(outcome.executed[4], outcome.executed[0], "seed {seed}");
        assert_eq!(outcome.checkpoint_ops, [2 * INTERVAL; 5], "seed {seed}");
    }
}

/// A few seeds of each scenario hold, and the crash scenario crashes the
/// syncing replica.
#[test]
fn a_few_seeds_of_each_scenario_hold() {
    for scenario in [sync::SCENARIO, sync::CRASH] {
        let pool = MessagePool::new(scenario.pool);
        for seed in 0..3 {
            let mut log = Log::new(0);
            let run = scenario.run;
            assert_eq!(
                run(seed, &mut log, &pool).err().map(|f| f.message),
                None,
                "{} seed {seed}",
                scenario.name
            );
        }
    }
    let _: Scenario = sync::CRASH;
}

/// Gate: commit latency on the healthy replicas while a peer syncs stays
/// within 10% of the latency with that peer kept out. Over the same seeds,
/// the commit latency p99 at the primary over the ops prepared after
/// replica 2 is let in, past the WAL, is compared with the same seeds with
/// it never let in, in the simulator's latency model
/// (`Latency::DATA_CENTER`).
#[test]
fn commit_latency_while_a_peer_syncs_stays_within_ten_percent() {
    const SEEDS: u64 = 16;
    let pool = MessagePool::new(2 * POOL);
    let mut latencies = [Vec::new(), Vec::new()];
    let mut repaired = 0;
    for seed in 0..SEEDS {
        for (k, release) in [None, Some(RELEASE)].into_iter().enumerate() {
            let (faults, plan) = behind(release);
            let outcome = run(seed, 3, faults, plan, &pool);
            assert_eq!(outcome.broken, None, "seed {seed}");
            assert_eq!(outcome.adopted, k as u64, "seed {seed}");
            repaired += outcome.grid_repaired;
            let after = outcome
                .commit_latencies
                .iter()
                .filter(|(at, _)| *at >= RELEASE);
            latencies[k].extend(after.map(|&(_, latency)| latency));
        }
    }
    let p99 = |v: &mut Vec<u64>| {
        v.sort_unstable();
        v[(v.len() * 99).div_ceil(100) - 1]
    };
    let (out, syncing) = (p99(&mut latencies[0]), p99(&mut latencies[1]));
    eprintln!(
        "commit latency p99 over {} and {} ops: {out} ns with replica 2 out, {syncing} ns \
         while it syncs ({repaired} blocks written back over {SEEDS} seeds)",
        latencies[0].len(),
        latencies[1].len()
    );
    assert!(repaired > 0, "replica 2 fetches blocks");
    assert!(
        syncing * 10 < out * 11,
        "p99 {syncing} ns while syncing, {out} ns without"
    );
}

#[test]
#[ignore]
fn debug_seed() {
    let seed: u64 = std::env::var("SEED").unwrap().parse().unwrap();
    let replicas: u8 = std::env::var("N").unwrap().parse().unwrap();
    let pool = MessagePool::new(2 * POOL);
    let (cluster, group) = ids(seed);
    let o = run_plan(
        seed,
        replicas,
        cluster,
        group,
        sync::FAULTS,
        sync::plan(replicas, 0),
        &pool,
        &mut Log::new(0),
    );
    eprintln!(
        "lagged_past {} incomplete {:?}\nunread {:?}\nunrepairable {:?} complete {:?} recovered {:?} lag_ended {:?} live {} up {:?} crashed {:?} adopted {} syncs {} restarts {} grid_unrepairable {} refused {} repaired {} checkpoints {:?}",
        o.lagged_past,
        o.incomplete,
        o.unread,
        o.unrepairable,
        o.complete,
        o.recovered,
        o.lag_ended,
        o.live,
        o.up,
        o.crashed,
        o.adopted,
        o.syncs,
        o.restarts,
        o.grid_unrepairable,
        o.grid_refused,
        o.grid_repaired,
        o.checkpoint_ops
    );
}
