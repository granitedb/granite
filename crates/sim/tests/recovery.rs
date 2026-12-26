//! Gates of T2.2.5 on the simulator: recovery after a crash and
//! recovering_head. The seed gates themselves are the `recovery` scenario
//! of the seed runner, and the liveness check the `replica` scenario.
//!
//! Each edge of the status diagram of document 02 section 1 has a test
//! here that finds it in a run, which passes every checker; the vsr crate's
//! unit tests cover recovering_head on its own.

use granite_io::message_pool::MessagePool;
use granite_sim::recovery::{self, HEAD, check};
use granite_sim::replica::{self, Faults, Outcome, POOL, ids, run, violation};
use granite_sim::runner::Log;
use granite_vsr::replica::Status;

/// Seeds an edge test looks through.
const SEEDS: u64 = 64;

/// Runs seeds of a group of `replicas` with `faults` of the seed until
/// `found` holds of an outcome, and returns that seed. Every run passes the
/// checkers of the recovery scenario.
fn find(replicas: u8, faults: impl Fn(u64) -> Faults, found: impl Fn(&Outcome) -> bool) -> u64 {
    let pool = MessagePool::new(POOL);
    for seed in 0..SEEDS {
        let (cluster, group) = ids(seed);
        let faults = faults(seed);
        let outcome = run(
            seed,
            replicas,
            cluster,
            group,
            faults,
            &pool,
            &mut Log::new(0),
        );
        let failed = violation(&outcome, faults).or_else(|| check(&outcome));
        assert_eq!(failed, None, "seed {seed}");
        assert_eq!(pool.counters().in_use, 0);
        if found(&outcome) {
            return seed;
        }
    }
    panic!("none of {SEEDS} seeds shows it");
}

fn edge(outcome: &Outcome, from: Status, to: Status) -> bool {
    outcome.transitions[from as usize][to as usize] > 0
}

/// Edge new -> normal: a replica on a freshly formatted data file starts
/// in status normal, in view 0, and with no fault never leaves it.
#[test]
fn edge_new_to_normal() {
    find(
        3,
        |_| Faults::NONE,
        |o| o.left_normal.is_none() && o.transitions == [[0; 4]; 4],
    );
}

/// Edges normal -> view_change and view_change -> normal: a view-change
/// quorum leaves the view, and the new view starts once its log is durable.
#[test]
fn edge_normal_to_view_change_and_back() {
    use Status::{Normal, ViewChange};
    find(
        3,
        |_| Faults::NETWORK_CRASHES,
        |o| edge(o, Normal, ViewChange) && edge(o, ViewChange, Normal),
    );
}

/// Edge restart -> recovering: a restarted replica loads its superblock and
/// WAL in status recovering, then takes the status they lead to.
#[test]
fn edge_restart_to_recovering() {
    find(3, |_| Faults::CRASHES, |o| o.restarts > 0);
}

/// Edge recovering -> normal: a backup restarted with a certain head, in a
/// view whose log it installed, is a backup again at once.
#[test]
fn edge_recovering_to_normal() {
    find(
        3,
        |_| Faults::CRASHES,
        |o| edge(o, Status::Recovering, Status::Normal),
    );
}

/// Edge recovering -> view_change: a restarted primary votes for the next
/// view and joins it, and a replica restarted in a view whose log it had
/// not installed resumes its view change.
#[test]
fn edge_recovering_to_view_change() {
    find(
        3,
        |_| Faults::CRASHES,
        |o| edge(o, Status::Recovering, Status::ViewChange),
    );
}

/// Edge recovering -> recovering_head: a restart whose head is uncertain.
#[test]
fn edge_recovering_to_recovering_head() {
    find(
        3,
        |_| HEAD,
        |o| edge(o, Status::Recovering, Status::RecoveringHead),
    );
}

/// Edge recovering_head -> view_change, then normal: a start_view from a
/// primary in status normal fixes the head. When the view and the log it
/// adopts are durable already, it passes view_change within one step,
/// which the driver sees as recovering_head -> normal.
#[test]
fn edge_recovering_head_to_view_change() {
    use Status::{Normal, RecoveringHead, ViewChange};
    find(
        3,
        |_| HEAD,
        |o| {
            edge(o, RecoveringHead, ViewChange) && edge(o, ViewChange, Normal)
                || edge(o, RecoveringHead, Normal)
        },
    );
}

/// No other edge: a replica reaches recovering and recovering_head only by
/// a restart, and leaves recovering_head only through view_change (which
/// the driver may see as a step to normal, above).
#[test]
fn no_other_edge() {
    use Status::{Normal, Recovering, RecoveringHead, ViewChange};
    let pool = MessagePool::new(POOL);
    for seed in 0..16 {
        let (cluster, group) = ids(seed);
        for (replicas, faults, _) in recovery::runs(seed) {
            let o = run(
                seed,
                replicas,
                cluster,
                group,
                faults,
                &pool,
                &mut Log::new(0),
            );
            for (from, to) in [
                (Normal, Recovering),
                (Normal, RecoveringHead),
                (ViewChange, Recovering),
                (ViewChange, RecoveringHead),
                (RecoveringHead, Recovering),
            ] {
                assert!(!edge(&o, from, to), "seed {seed}: {from:?} -> {to:?}");
            }
        }
    }
}

/// The counter gate: over the damaged-head runs of 32 seeds, every restart
/// the checker finds with an uncertain head takes status recovering_head
/// (the run's checker fails otherwise), and every other one goes straight
/// to normal recovery, damaged prepares at the head included. A WAL that
/// ends before the headers the superblock names begin counts as uncertain:
/// the replica cannot check its log against them.
#[test]
fn recovering_head_is_entered_only_when_the_head_is_uncertain() {
    let pool = MessagePool::new(POOL);
    let (mut restarts, mut head, mut uncertain, mut needless, mut gap) = (0, 0, 0, 0, 0);
    let mut damaged = [0; 2];
    for seed in 0..32 {
        let (cluster, group) = ids(seed);
        for replicas in [3, 5] {
            let o = run(
                seed,
                replicas,
                cluster,
                group,
                HEAD,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(
                violation(&o, HEAD).or_else(|| check(&o)),
                None,
                "seed {seed}"
            );
            (restarts, head, uncertain) = (
                restarts + o.restarts,
                head + o.head_restarts,
                uncertain + o.uncertain_restarts,
            );
            needless += o.needless_head_restarts;
            gap += o.gap_restarts;
            damaged = [
                damaged[0] + o.head_damaged[0],
                damaged[1] + o.head_damaged[1],
            ];
        }
    }
    eprintln!(
        "{restarts} restarts, {head} in recovering_head, {uncertain} with the head uncertain \
         ({gap} of them with a WAL short of the superblock's headers), {needless} in \
         recovering_head with it certain; heads damaged: {} header entries, {} prepares",
        damaged[0], damaged[1]
    );
    assert!(damaged[0] > 0 && damaged[1] > 0, "both damages happen");
    assert!(
        uncertain > 0 && restarts > head,
        "both kinds of restart happen"
    );
    assert_eq!((head, needless), (uncertain, 0));
}

/// A few seeds of groups crashing at once: every replica crashes, restarts
/// and the group completes its logs with every op committed before.
#[test]
fn a_group_that_crashes_at_once_recovers() {
    let pool = MessagePool::new(POOL);
    for seed in 0..8 {
        let (cluster, group) = ids(seed);
        for (replicas, faults, _) in recovery::runs(seed).into_iter().skip(2) {
            let o = run(
                seed,
                replicas,
                cluster,
                group,
                faults,
                &pool,
                &mut Log::new(0),
            );
            assert_eq!(
                violation(&o, faults).or_else(|| check(&o)),
                None,
                "seed {seed}"
            );
            assert!(o.crashed.len() >= usize::from(replicas), "seed {seed}");
            assert_eq!(o.restarts, o.crashed.len() as u64, "seed {seed}");
            assert!(o.complete.is_some(), "seed {seed}");
        }
    }
}

/// The liveness gate's case: a crash takes down the only intact copy of an
/// op, the replica restarts, and the logs are complete and identical after
/// all, in the `replica` scenario's runs.
#[test]
fn an_op_whose_only_intact_copy_crashed_is_repaired_after_the_restart() {
    let wal = Faults::WAL_NETWORK_CRASHES;
    find(
        3,
        |_| wal,
        |o| o.sole_copies > 0 && o.complete.is_some() && o.unrepairable.is_none(),
    );
}

/// Seeds that once stalled now recover and complete, every run of them,
/// with no exclusion: 2415, whose only intact copy of a committed op sat
/// past a hole in a restarted replica's WAL; 3451 and 7272, whose replica
/// in recovering_head had a durable view ahead of the group's; 163, whose
/// restarted replica repaired damaged slots one per timeout; 4522, whose
/// 3-replica run with damaged heads was stuck by design (`Outcome::stuck`:
/// an uncommitted op with no intact copy, and the third replica in
/// recovering_head, left no nack quorum) before T2.2.10's replication
/// changes; since them, that run is not stuck with direct replication
/// either.
#[test]
fn seeds_that_once_stalled_recover() {
    let pool = MessagePool::new(POOL);
    let outcomes = |seed: u64| {
        let (cluster, group) = ids(seed);
        recovery::runs(seed).map(|(replicas, faults, _)| {
            let outcome = run(
                seed,
                replicas,
                cluster,
                group,
                faults,
                &pool,
                &mut Log::new(0),
            );
            let failed = violation(&outcome, faults).or_else(|| check(&outcome));
            assert_eq!(failed, None, "seed {seed}, {replicas} replicas");
            outcome
        })
    };
    for seed in [163, 2415, 3451, 4522, 7272] {
        for (i, outcome) in outcomes(seed).iter().enumerate() {
            assert!(outcome.complete.is_some(), "seed {seed}, run {i}");
            assert_eq!(outcome.stuck, None, "seed {seed}, run {i}");
        }
    }
}

/// Recovery seed 942, its 3-replica run with damaged heads, WAL faults,
/// network faults and crashes, ends stuck by design (`Outcome::stuck`): an
/// uncommitted op, 594, with no intact live copy that too few do_view_changes
/// nack to truncate. The recovery checks skip its liveness check, and it
/// breaks no invariant.
#[test]
fn a_view_change_with_too_few_nacks_is_stuck_by_design() {
    let pool = MessagePool::new(POOL);
    let (cluster, group) = ids(942);
    let (replicas, faults, _) = (recovery::runs(942).into_iter())
        .find(|&(replicas, _, name)| replicas == 3 && name.starts_with("damaged heads"))
        .expect("a 3-replica run with damaged heads");
    let outcome = run(
        942,
        replicas,
        cluster,
        group,
        faults,
        &pool,
        &mut Log::new(0),
    );
    assert_eq!(outcome.stuck, Some(594));
    assert_eq!(violation(&outcome, faults), None);
}

/// Seed 291 of the replica scenario once stopped at a new primary that,
/// installing, cut its headers learned in an earlier view where the
/// selected log differs (433 to 496 down to 433 to 492, its last prepare
/// 343), so that its last 64 headers reached into a gap, and then sent its
/// own do_view_change again on a heartbeat.
#[test]
fn a_new_primary_keeps_its_last_headers_held() {
    let pool = MessagePool::new(replica::SCENARIO.pool);
    let result = (replica::SCENARIO.run)(291, &mut Log::new(0), &pool);
    assert!(result.is_ok(), "{:?}", result.err().map(|f| f.message));
}

/// Seeds of the recovery scenario that once failed now pass: 24564, where a
/// replica restarted with an uncertain head nacked an op it had acknowledged
/// before the crash; 32747, where the checker took a truncation in a later
/// view for one of an op committed after it; 24959, where a restart whose
/// WAL lost a header write in the middle of the log, its slot corrupt,
/// found the head certain and cut every op after it, committed ones too;
/// 89659, which failed with a truncation of a committed op.
#[test]
fn seeds_that_once_failed_pass() {
    let pool = MessagePool::new(recovery::SCENARIO.pool);
    for seed in [24564, 24959, 32747, 89659] {
        let result = (recovery::SCENARIO.run)(seed, &mut Log::new(0), &pool);
        assert!(
            result.is_ok(),
            "seed {seed}: {:?}",
            result.err().map(|f| f.message)
        );
    }
}
