//! Gates of T2.2.8 on the simulator. The seed gate itself, invariant 5 under
//! clock faults, is the `clock` scenario of the seed runner.

use granite_base::constants::FORMAT;
use granite_io::message_pool::MessagePool;
use granite_sim::clock::SCENARIO;
use granite_sim::replica::{
    ClockFaults, FAULT_DURATION, Faults, MILLISECOND, Outcome, POOL, Plan, REQUESTS, ids, run_plan,
};
use granite_sim::runner::{self, Log};

const MS: i64 = MILLISECOND as i64;
/// Requests a primary queues while it assigns no timestamps.
const QUEUED: u64 = FORMAT.pipeline_depth;

/// Runs `replicas` replicas from `seed` with `faults`, by the plan of
/// `plan`'s faults.
fn run(seed: u64, replicas: u8, faults: Faults, plan: Faults, pool: &MessagePool) -> Outcome {
    let (cluster, group) = ids(seed);
    let plan = Plan::of(plan);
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

/// Replica 0, the primary of view 0, has a wall clock a second away from
/// the others'. It assigns no timestamp, so prepares nothing; it falls
/// silent, and a view change follows whose primary serves every request.
#[test]
fn a_primary_a_second_out_assigns_no_timestamps_and_a_view_change_follows() {
    let pool = MessagePool::new(POOL);
    for seed in 0..8 {
        for replicas in [3, 5] {
            for offset in [1_000 * MS, -1_000 * MS] {
                let clock = ClockFaults {
                    nodes: 1,
                    offset: (offset, offset),
                    ..ClockFaults::default()
                };
                let faults = Faults {
                    clock,
                    ..Faults::NONE
                };
                let outcome = run(seed, replicas, faults, Faults::NONE, &pool);
                let at = format!("seed {seed}, {replicas} replicas, {offset} ns");
                assert_eq!(outcome.prepared[0], 0, "{at}");
                assert!(outcome.view_max >= 1, "{at}");
                assert_eq!((&outcome.lost, &outcome.broken), (&None, &None), "{at}");
                // Every replica executes the same requests: all but those
                // queued at replica 0, which its view change drops, as it
                // drops any queue until client sessions (T2.2.9).
                for executed in &outcome.executed {
                    assert_eq!(executed, &outcome.executed[1], "{at}");
                    assert!(executed.len() as u64 >= REQUESTS - QUEUED, "{at}");
                }
            }
        }
    }
}

/// Backups never read a clock while executing: with their clocks set to
/// random values, the replicas execute the same ops with the same
/// timestamps and bodies, and hold the same log, as with true clocks. All
/// backups are set within the clock tolerance, so that the primary keeps
/// its quorum of clocks; or a minority of them anywhere within a day.
#[test]
fn backups_clocks_at_random_leave_the_storage_byte_identical() {
    let pool = MessagePool::new(POOL);
    let day = 86_400_000 * MS;
    for seed in 0..8 {
        for replicas in [3_u8, 5] {
            let exact = run(seed, replicas, Faults::NONE, Faults::NONE, &pool);
            for executed in &exact.executed {
                assert_eq!(executed.len() as u64, REQUESTS, "seed {seed}");
            }
            let backups = (1 << replicas) - 2;
            let minority = (1 << replicas) - (1 << (replicas / 2 + 1));
            for clock in [
                ClockFaults {
                    nodes: backups,
                    offset: (-5 * MS, 5 * MS),
                    drift: 200_000,
                    ..ClockFaults::default()
                },
                ClockFaults {
                    nodes: minority,
                    offset: (-day, day),
                    drift: 200_000,
                    ..ClockFaults::default()
                },
            ] {
                let faults = Faults {
                    clock,
                    ..Faults::NONE
                };
                let skewed = run(seed, replicas, faults, Faults::NONE, &pool);
                let at = format!("seed {seed}, {replicas} replicas, {clock:?}");
                assert_eq!(skewed.executed, exact.executed, "{at}");
                assert_eq!(skewed.heads, exact.heads, "{at}");
            }
        }
    }
}

/// With every clock within 1 ms of true time, under load and through the
/// view changes of message faults, every timestamp a primary assigns is
/// within 2 ms of true time.
#[test]
fn with_clocks_within_1_ms_timestamps_stay_within_2_ms_of_true_time() {
    let pool = MessagePool::new(POOL);
    let clock = ClockFaults {
        nodes: u8::MAX,
        offset: (-750_000, 750_000),
        drift: 40_000,
        ..ClockFaults::default()
    };
    let seconds = FAULT_DURATION.div_ceil(1_000 * MILLISECOND) as i64;
    assert!(clock.offset.1 + clock.drift * seconds <= MS, "within 1 ms");
    let (mut worst, mut prepared, mut runs) = (0, 0, 0);
    for seed in 0..16 {
        for replicas in [3, 5] {
            for base in [Faults::NONE, Faults::MESSAGES] {
                let faults = Faults { clock, ..base };
                let outcome = run(seed, replicas, faults, base, &pool);
                assert_eq!((&outcome.lost, &outcome.broken), (&None, &None));
                worst = worst.max(outcome.timestamp_error);
                prepared += outcome.prepared.iter().sum::<u64>();
                runs += 1;
            }
        }
    }
    println!("{prepared} timestamps in {runs} runs, at most {worst} ns from true time");
    assert!(prepared > 0);
    assert!(worst <= 2 * MILLISECOND, "{worst} ns from true time");
}

/// The seed gate's scenario passes its first seeds, and seed 459, where
/// the primary of view 4 installs its log after view 5 committed an op that
/// view 4's nacks drop: no commit is lost, as view 4 can commit nothing.
#[test]
fn the_clock_scenario_passes() {
    let pool = MessagePool::new(SCENARIO.pool);
    for seed in [0, 1, 2, 3, 459] {
        let mut log = Log::new(16);
        if let Err(failure) = runner::run(&SCENARIO, seed, &mut log, &pool) {
            panic!(
                "{}",
                runner::report(&SCENARIO, seed, "test", &failure, &log)
            );
        }
    }
}
