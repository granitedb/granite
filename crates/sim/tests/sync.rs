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
    run_plan(
        seed,
        replicas,
        cluster,
        group,
        faults,
        plan,
        pool,
        &mut Log::new(0),
    )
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

/// A few seeds of each scenario hold, and they test what they are for: in
/// most runs the lagging replica passes the WALs and syncs, storage
/// converges, and in the crash scenario it crashes while it syncs.
#[test]
fn a_few_seeds_of_each_scenario_hold_and_sync() {
    const SEEDS: u64 = 4;
    let pool = MessagePool::new(2 * POOL);
    for (name, sync_crash) in [("sync", 0), ("sync-crash", 1)] {
        let (mut runs, mut lagged, mut synced, mut crashes, mut converged) = (0, 0, 0, 0, 0);
        for seed in 0..SEEDS {
            let (cluster, group) = ids(seed);
            for replicas in [3, 5] {
                let plan = sync::plan(replicas, sync_crash * sync::SYNC_CRASH);
                let mut log = Log::new(0);
                let outcome = run_plan(
                    seed,
                    replicas,
                    cluster,
                    group,
                    sync::FAULTS,
                    plan,
                    &pool,
                    &mut log,
                );
                assert_eq!(
                    sync::verdict(&outcome, replicas),
                    None,
                    "{name} seed {seed}"
                );
                runs += 1;
                lagged += u64::from(outcome.lagged_past);
                synced += u64::from(outcome.adopted > 0);
                crashes += outcome.sync_crashes;
                converged += outcome.converged;
            }
        }
        eprintln!(
            "{name}: {runs} runs, {lagged} lagged past the WALs, {synced} synced, {crashes} \
             crashes while syncing, {converged} checkpoints converged"
        );
        assert!(2 * lagged >= runs && synced >= lagged, "{name}");
        assert!(converged > 0, "{name}");
        assert_eq!(crashes > 0, sync_crash > 0, "{name}");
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
