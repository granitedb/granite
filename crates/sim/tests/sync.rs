//! Gates of T2.2.7 on the simulator. The seed gates themselves are the
//! `sync` and `sync-crash` scenarios of the seed runner.

use granite_base::constants::FORMAT;
use granite_io::message_pool::MessagePool;
use granite_sim::recovery::exclusions;
use granite_sim::replica::{
    FAULT_DURATION, Faults, Lone, LoneFault, MILLISECOND, Outcome, POOL, Plan, beyond_repair,
    grid_reports, held, ids, run_plan, unservable, violation,
};
use granite_sim::runner::{Log, Scenario};
use granite_sim::sync::{self, LAG_UNTIL, REQUESTS};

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
        // The lag may also end when the faults stop, and the replica then
        // syncs as well if the others went past the WALs meanwhile.
        assert!(2 * synced >= runs && synced >= lagged, "{name}");
        assert!(converged > 0, "{name}");
        assert_eq!(crashes > 0, sync_crash > 0, "{name}");
    }
    let _: Scenario = sync::CRASH;
}

/// Gate: commit latency on the healthy replicas while a peer syncs stays
/// within 10% of the latency with that peer kept out. Replica 2 is let in
/// once the others have executed past the WAL (`sync::LAG_UNTIL`); over the
/// same seeds, the commit latency p99 at the primary over the ops prepared
/// after that moment is compared with the same seeds with it never let in,
/// in the simulator's latency model (`Latency::DATA_CENTER`).
#[test]
fn commit_latency_while_a_peer_syncs_stays_within_ten_percent() {
    const SEEDS: u64 = 16;
    let pool = MessagePool::new(2 * POOL);
    let mut latencies = [Vec::new(), Vec::new()];
    let mut repaired = 0;
    for seed in 0..SEEDS {
        let (faults, plan) = behind(None);
        let lag = Plan {
            lag: Some((2, sync::LAG_UNTIL)),
            ..plan
        };
        let syncing = run(
            seed,
            3,
            Faults {
                cut_off: 0,
                ..faults
            },
            lag,
            &pool,
        );
        let out = run(seed, 3, faults, plan, &pool);
        assert_eq!(
            (&syncing.broken, &out.broken),
            (&None, &None),
            "seed {seed}"
        );
        assert!(syncing.lagged_past, "seed {seed}");
        assert_eq!((syncing.adopted, out.adopted), (1, 0), "seed {seed}");
        repaired += syncing.grid_repaired;
        let since = syncing.lag_ended.expect("let in");
        for (k, outcome) in [out, syncing].iter().enumerate() {
            let after = (outcome.commit_latencies.iter()).filter(|(at, _)| *at >= since);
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

/// The liveness check excuses incomplete logs only while a replica asks for
/// a checkpoint with fewer than a replication quorum of other replicas
/// alive and not syncing themselves, as it adopts one only once that many
/// peers named it and a syncing replica names none; with a quorum of them
/// it still reports them, and the excuse has its own label. A replica that
/// loads a checkpoint is never excused.
#[test]
fn incomplete_logs_are_excused_only_for_a_sync_without_a_quorum_of_peers() {
    let mut outcome = Outcome {
        executed: vec![Vec::new(); 3],
        live: 3,
        certain: 3,
        recovered: Some(0),
        complete: None,
        up: vec![true; 3],
        asking: vec![false, false, true],
        naming: 2,
        ..Outcome::default()
    };
    let reported = violation(&outcome, sync::FAULTS);
    assert!(
        reported.is_some_and(|m| m.contains("not complete and identical")),
        "replica 2 has both peers alive and syncs"
    );
    assert!(exclusions(&outcome, sync::FAULTS).is_empty());
    (outcome.live, outcome.naming) = (2, 1);
    assert_eq!(violation(&outcome, sync::FAULTS), None, "one peer alive");
    assert_eq!(
        exclusions(&outcome, sync::FAULTS),
        ["syncing with fewer than a replication quorum of peers live"]
    );
    (outcome.live, outcome.naming) = (3, 1);
    assert_eq!(
        violation(&outcome, sync::FAULTS),
        None,
        "one peer syncs too"
    );
    assert_eq!(
        exclusions(&outcome, sync::FAULTS),
        ["syncing with fewer than a replication quorum of peers live"]
    );
    // Only the replica asking skips its grid checks: replica 1 fetches, so
    // reads from its peers, and replica 0 is in status normal.
    assert_eq!(
        (0..3).map(|i| unservable(&outcome, i)).collect::<Vec<_>>(),
        [false, false, true]
    );
    // A fetching replica names its checkpoint once its fetch ends: with it,
    // a quorum of peers can name one, and a stalled fetch is reported.
    outcome.naming = 2;
    assert!(
        violation(&outcome, sync::FAULTS).is_some(),
        "a fetcher names"
    );
    assert!(!unservable(&outcome, 2));
    outcome.naming = 1;
    // A replica that loads the checkpoint it adopted needs each block from
    // any one peer: a stalled tour is reported, with one peer alive too.
    outcome.asking = vec![false; 3];
    assert!(violation(&outcome, sync::FAULTS).is_some(), "fetching");
    assert!(exclusions(&outcome, sync::FAULTS).is_empty());
}

/// A fetching replica's grid check skips a block its tour has not brought
/// yet (`Replica::unfetched`), damaged or not, which the completeness check
/// covers, and reports a block the tour went past that it does not hold as
/// written: missing, damaged by a fault, or wrong. In sync seed 1644 the
/// tour waits on a block beyond repair, and one it has not reached yet is
/// not reported.
#[test]
fn a_fetching_replica_skips_only_the_blocks_its_tour_has_not_brought() {
    assert!(!grid_reports(false, true), "not brought yet");
    assert!(grid_reports(false, false), "brought, not as written");
    assert!(!grid_reports(true, false), "brought, as written");
}

/// Sync seed 3972, 3 replicas: replica 0 is down for good; replicas 1 and 2
/// end in a view change, both with ops 1 to 570 committed and executed.
/// Replica 1's log names ops to 578 by headers alone, and it wrote op 571
/// before a restart, not durably since, so may have acknowledged it and
/// never nacks it (`Replica::nacks`); replica 2's log ends at op 570 and
/// nacks it. No live replica holds op 571's prepare, so it is unrepairable,
/// and with 1 nack against a nack quorum of 2 no new primary truncates it:
/// the view change is stuck by design (`Outcome::stuck`). The checker finds
/// it as it scans to the highest head a live log names, past every prepare
/// a live replica holds.
#[test]
fn an_op_named_by_headers_alone_is_stuck_by_design() {
    let pool = MessagePool::new(sync::SCENARIO.pool);
    let outcome = run(3972, 3, sync::FAULTS, sync::plan(3, 0), &pool);
    assert_eq!(outcome.stuck, Some(571));
    assert_eq!(violation(&outcome, sync::FAULTS), None);
}

/// The liveness check excuses incomplete logs for a fetching replica only
/// when a block it has still to fetch is beyond repair, its only intact
/// copy down, under its own label; with an intact live copy of every block
/// it still has to fetch, a stalled tour is reported.
#[test]
fn incomplete_logs_are_excused_for_a_fetch_only_when_a_block_is_beyond_repair() {
    let mut outcome = Outcome {
        executed: vec![Vec::new(); 3],
        live: 2,
        certain: 2,
        recovered: Some(0),
        complete: None,
        up: vec![true, false, true],
        asking: vec![false; 3],
        fetch_blocked: true,
        ..Outcome::default()
    };
    assert_eq!(violation(&outcome, sync::FAULTS), None);
    assert_eq!(
        exclusions(&outcome, sync::FAULTS),
        ["a fetching replica's block whose only intact copy is down"]
    );
    outcome.fetch_blocked = false; // A live peer holds the block intact.
    let reported = violation(&outcome, sync::FAULTS);
    assert!(reported.is_some_and(|m| m.contains("not complete and identical")));
    assert!(exclusions(&outcome, sync::FAULTS).is_empty());
}

/// Sync seed 529, 3 replicas: replica 1 executes 752 ops and goes down
/// for good; replica 0 executes 746 and holds ops 1 to 754, op 291's slot
/// damaged by a WAL fault; replica 2's log ends at op 290. Op 291, which
/// executed, has its only intact copy on replica 1: it is beyond repair,
/// and excuses the incomplete logs under the liveness check's own clause.
/// (Seeds 6396 and then 1088 showed this until T2.2.10's replication
/// changes moved their faults.)
#[test]
fn only_an_op_no_live_wal_keeps_intact_is_unrepairable() {
    let pool = MessagePool::new(sync::SCENARIO.pool);
    let outcome = run(529, 3, sync::FAULTS, sync::plan(3, 0), &pool);
    assert_eq!(outcome.unrepairable, Some(291));
    assert_eq!(
        outcome.executed[2].len(),
        290,
        "replica 2 executed up to op 291"
    );
    assert_eq!(exclusions(&outcome, sync::FAULTS), ["unrepairable"]);
    assert_eq!(violation(&outcome, sync::FAULTS), None);
}

/// Sync seed 8504, 3 replicas, at the end all in a view change: replica
/// 0's slot of op 713 is damaged; replica 1 wrote op 713 and restarted
/// before it was durable, so it may have acknowledged it; replica 2's log
/// ends at op 712. By their do_view_changes (`Replica::nacks`) only replica
/// 2 nacks op 713, against a nack quorum of 2: no new primary truncates it,
/// and the view change is stuck by design (`Outcome::stuck`), which excuses
/// the recovery check. (Seed 3529 showed this until the fallback's quorum
/// rule moved its faults.)
#[test]
fn an_op_a_restarted_replica_may_have_written_is_stuck_by_design() {
    let pool = MessagePool::new(sync::SCENARIO.pool);
    let outcome = run(8504, 3, sync::FAULTS, sync::plan(3, 0), &pool);
    assert_eq!(outcome.stuck, Some(713));
    assert_eq!(violation(&outcome, sync::FAULTS), None);
}

/// Sync seed 6396 without its storage faults: of 3 replicas, replica 2
/// lags from the start; replica 0 crashes for good at 185 ms, past op 960
/// and below the WAL of 1,024 (it executed 996 by ring, 994 directly; at
/// 200 ms it ran past the WAL, once a lagging backup kept a pipeline of
/// repairs in flight), and every replica crashes at 250 ms and restarts, so that replica 1's
/// log starts at its checkpoint 960 and its WAL keeps ops 1 to 959 intact.
/// Replica 2, less than a WAL behind the head, completes its log from
/// replica 1 alone: the headers before the checkpoint that replica 1's WAL
/// holds, chained to it, then their prepares by checksum. No check is
/// excused, and the logs end complete and identical.
#[test]
fn a_lagging_replica_repairs_from_a_peer_wal_before_its_checkpoint() {
    let faults = Faults {
        grid: true,
        restart: true,
        lone: Some(Lone {
            replica: 0,
            fault: LoneFault::Crash,
            at: 185 * MILLISECOND,
            length: 0,
        }),
        crash_all: Some(250 * MILLISECOND),
        ..Faults::NONE
    };
    let plan = Plan {
        requests: REQUESTS,
        burst_every: 2,
        duration: FAULT_DURATION,
        lag: Some((2, LAG_UNTIL)),
        ..Plan::of(faults)
    };
    let pool = MessagePool::new(sync::SCENARIO.pool);
    let outcome = run(1, 3, faults, plan, &pool);
    let ops = outcome.executed[0].len() as u64;
    assert!(
        INTERVAL < ops && ops < FORMAT.wal_slot_count,
        "replica 0 executed {ops}"
    );
    assert_eq!(outcome.up, [false, true, true]);
    assert_eq!(outcome.unrepairable, None);
    assert!(exclusions(&outcome, faults).is_empty());
    assert_eq!(violation(&outcome, faults), None);
    assert!(outcome.complete.is_some(), "the logs ended complete");
    assert_eq!(outcome.executed[2], outcome.executed[1]);
}

/// Seeds the seed gates once failed, each through its scenario: a
/// replica's checkpoint asked for while its superblock was opening (sync
/// 1050); a resent prepare at the checkpoint op acknowledged again (sync
/// 678); headers from a peer whose log starts at a checkpoint, then the
/// prepares before that checkpoint only its WAL still held (sync 1219); a
/// lagging replica with one peer alive (sync 1028); a block asked of a
/// syncing replica, which stayed silent (sync-crash 415); a sync crash
/// after the faults stopped (sync-crash 372); a block whose only intact
/// copy went down with its replica (sync 853); a read
/// that failed once, its block then asked only of peers, one of them down
/// for good (sync-crash 1461, sync 1226); a replica at op 0 whose
/// primary's commit stayed within a WAL of it while its head did not (sync
/// 1874); a block asked of a replica behind the asker that held it whole
/// and stayed silent (sync-crash 1022); a lagging replica that became the
/// new primary of a view change while it asked, then adopted a checkpoint
/// past the log its view change selected (sync 253); a replica whose only
/// intact copy of committed ops was a copy its WAL kept past an uncertain
/// head, which it never took into its own log (sync 3210); a fetching
/// replica whose tour waited on a block whose only intact copy was down
/// (sync 2876, 3884); a lagging replica of 3 within a WAL of the head whose
/// only live peer's log starts at its checkpoint, with an op before it whose
/// only intact copy was on the peer down for good (sync 6396); of 5, one
/// down for good and two asking for a checkpoint at once, which only the
/// other two name, below a quorum (sync 1800); an op a restarted replica
/// may have written, its only copy damaged (sync 3529).
#[test]
fn seeds_that_once_failed_pass() {
    let cases = [
        (sync::SCENARIO, 1050),
        (sync::SCENARIO, 678),
        (sync::SCENARIO, 1219),
        (sync::SCENARIO, 1028),
        (sync::CRASH, 415),
        (sync::CRASH, 372),
        (sync::CRASH, 1461),
        (sync::SCENARIO, 853),
        (sync::SCENARIO, 1226),
        (sync::SCENARIO, 1874),
        (sync::CRASH, 1022),
        (sync::SCENARIO, 253),
        (sync::SCENARIO, 3210),
        (sync::SCENARIO, 2876),
        (sync::SCENARIO, 3884),
        (sync::SCENARIO, 6396),
        (sync::SCENARIO, 1800),
        (sync::CRASH, 1800),
        (sync::SCENARIO, 3529),
        (sync::CRASH, 3529),
        (sync::SCENARIO, 1644),
        (sync::SCENARIO, 3972),
        (sync::CRASH, 3972),
    ];
    let pool = MessagePool::new(sync::SCENARIO.pool);
    for (scenario, seed) in cases {
        let mut log = Log::new(0);
        let failure = (scenario.run)(seed, &mut log, &pool).err();
        assert_eq!(
            failure.map(|f| f.message),
            None,
            "{} seed {seed}",
            scenario.name
        );
    }
}

/// An unfinished grid read is reported when another live replica holds the
/// block intact, as repair could have finished it; only when no live
/// replica does, the only intact copy being down, is it excused.
#[test]
fn an_unfinished_read_is_excused_only_when_no_live_peer_holds_the_block() {
    let mut outcome = Outcome {
        executed: vec![Vec::new(); 3],
        live: 3,
        certain: 3,
        recovered: Some(0),
        complete: Some(0),
        up: vec![true; 3],
        asking: vec![false; 3],
        unread: Some("replica 0 did not finish a read of block 3".into()),
        unread_excused: false,
        ..Outcome::default()
    };
    let reported = violation(&outcome, sync::FAULTS);
    assert!(reported.is_some_and(|m| m.contains("did not finish a read")));
    outcome.unread_excused = true;
    assert_eq!(violation(&outcome, sync::FAULTS), None);
}

/// A block left damaged at the end is reported when another live replica
/// holds it intact, as repair could have fixed it; only when no live
/// replica does, the only intact copy being down, is it excused.
#[test]
fn a_damaged_block_is_excused_only_when_no_live_peer_holds_it() {
    let mut outcome = Outcome {
        executed: vec![Vec::new(); 3],
        live: 3,
        certain: 3,
        recovered: Some(0),
        complete: Some(0),
        up: vec![true; 3],
        asking: vec![false; 3],
        grid_damaged: Some("replica 1's grid does not hold block 62 as written".into()),
        damaged_excused: false,
        ..Outcome::default()
    };
    let reported = violation(&outcome, sync::FAULTS);
    assert!(reported.is_some_and(|m| m.contains("does not hold block 62")));
    outcome.damaged_excused = true;
    assert_eq!(violation(&outcome, sync::FAULTS), None);
}

/// A block is beyond repair only when every live replica lacks it or holds
/// it damaged where an injected fault hit: a live replica that holds it
/// intact could give it, and bytes no fault explains are a bug, both
/// reported.
#[test]
fn a_block_is_beyond_repair_only_when_faults_explain_every_live_copy() {
    use granite_sim::replica::Held::{Absent, Damaged, Intact, Wrong};
    assert!(beyond_repair(&[Damaged, Absent]));
    assert!(beyond_repair(&[Damaged, Damaged, Absent]));
    assert!(
        !beyond_repair(&[Damaged, Intact, Absent]),
        "a live peer holds it"
    );
    assert!(
        !beyond_repair(&[Damaged, Wrong, Absent]),
        "bytes no fault explains"
    );
    assert!(!beyond_repair(&[Wrong, Absent]), "the reader's own bytes");
}

/// A fetching replica's copy of a block is absent only while its sync has
/// still to fetch the block; one its state says it holds, with bytes no
/// injected fault explains, is a bug, and stays reported as one.
#[test]
fn a_block_a_fetching_replica_holds_with_wrong_bytes_is_wrong() {
    use granite_sim::replica::Held::{Absent, Damaged, Intact, Wrong};
    assert_eq!(held(false, false, false), Wrong, "held, bytes unexplained");
    assert_eq!(held(false, false, true), Absent, "still to fetch");
    assert_eq!(held(false, true, false), Damaged);
    assert_eq!(held(true, false, true), Intact);
    assert!(!beyond_repair(&[Damaged, held(false, false, false)]));
}
