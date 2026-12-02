//! Gates of T2.3.2 on the simulator: client histories of a replicated
//! group checked for linearizability. The seed gates themselves are the
//! `clients` and `clients-retry` scenarios of the seed runner.

use granite_io::message_pool::MessagePool;
use granite_sim::clients::{
    CALLS, CLIENTS, MESSAGES, POOL, RETRY, SCENARIO, catalog, run, violation,
};
use granite_sim::linearizability;
use granite_sim::replica::Faults;
use granite_sim::runner::{self, Log};

/// With no fault every call is replied to, and with message faults or
/// crashes some get no reply, executed or not; every history is
/// linearizable.
#[test]
fn the_correct_group_gives_linearizable_histories_with_and_without_replies() {
    let pool = MessagePool::new(POOL);
    let (mut executed, mut not) = (0, 0);
    for seed in 0..8 {
        for (replicas, faults) in [(3, Faults::NONE), (3, MESSAGES), (3, Faults::CRASHES)] {
            let history = run(seed, replicas, faults, false, 0, &pool, &mut Log::new(0));
            let calls = history.calls();
            assert_eq!(violation(&history, faults), None, "seed {seed}");
            if !faults.active() {
                assert_eq!(calls.len() as u64, CALLS, "seed {seed}");
            }
            for open in calls.iter().filter(|c| c.reply.is_none()) {
                match open.hint {
                    Some(_) => executed += 1,
                    None => not += 1,
                }
            }
        }
    }
    println!("calls with no reply: {executed} executed, {not} not");
    assert!(
        executed > 0 && not > 0,
        "both outcomes of a call with no reply"
    );
}

/// The injected bug: a client sends a late request again, the group
/// executes it twice, and the runner's report names the seed, the call
/// that cannot be placed and a minimised history.
#[test]
fn a_write_executed_twice_is_found_and_reported() {
    let pool = MessagePool::new(POOL);
    let mut log = Log::new(16);
    let failed = (0..200).find_map(|seed| {
        log.clear();
        let failure = runner::run(&RETRY, seed, &mut log, &pool).err()?;
        Some((seed, failure))
    });
    let (seed, failure) = failed.expect("a seed of 200 executes a retried write twice");
    let report = runner::report(&RETRY, seed, "test", &failure, &log);
    println!("{report}");
    assert_eq!(failure.checker, "linearizability");
    assert!(report.contains(&format!("FAILED seed {seed} of scenario clients-retry")));
    assert!(report.contains("the first call that cannot be placed is"));
    assert!(report.contains("minimised history"));
    // The same seeds pass without the bug.
    for seed in 0..=seed {
        log.clear();
        assert_eq!(
            runner::run(&SCENARIO, seed, &mut log, &pool),
            Ok(()),
            "seed {seed}"
        );
    }
}

/// The view hint (T2.2.14): clients sent to a backup first are answered
/// with the view and go straight to the primary. Each gives up only that
/// first call, which no replica executed; without the hint each would wait
/// out its timeout at replica 1, then at replica 2, and give up two.
#[test]
fn a_client_sent_to_a_backup_reaches_the_primary_through_the_hint() {
    let pool = MessagePool::new(POOL);
    for seed in 0..8 {
        let history = run(seed, 3, Faults::NONE, false, 1, &pool, &mut Log::new(0));
        let calls = history.calls();
        assert!(
            linearizability::check(&catalog(), calls).is_ok(),
            "seed {seed}"
        );
        let open: Vec<_> = calls.iter().filter(|c| c.reply.is_none()).collect();
        assert_eq!(open.len() as u32, CLIENTS, "seed {seed}");
        assert!(open.iter().all(|c| c.hint.is_none()), "never executed");
        assert_eq!(calls.len() as u64, CALLS, "seed {seed}");
    }
}
