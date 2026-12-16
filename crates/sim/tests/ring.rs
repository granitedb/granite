//! Gates of T2.2.10, ring replication with fallback, on the simulator. The
//! seed gates of T2.2.2, T2.2.3 and T2.2.4 run with it too: it is the
//! replica's default, and the `replica` scenario checks in each run with no
//! faults in which no backup refused a prepare for lack of room that the
//! primary sent each prepare to one replica only.

use granite_io::message_pool::MessagePool;
use granite_sim::replica::{Faults, Outcome, POOL, REQUESTS, TICK, ids, run, violation};
use granite_sim::runner::Log;
use granite_vsr::replica::RING_FALLBACK_TICKS;

const SEEDS: u64 = 16;

fn group(seed: u64, replicas: u8, faults: Faults, pool: &MessagePool) -> Outcome {
    let (cluster, group) = ids(seed);
    let outcome = run(
        seed,
        replicas,
        cluster,
        group,
        faults,
        pool,
        &mut Log::new(0),
    );
    assert_eq!(violation(&outcome, faults), None, "seed {seed}");
    assert_eq!(pool.counters().in_use, 0);
    outcome
}

/// The commit latency at quantile `q` percent, in nanoseconds.
fn quantile(latencies: &mut [u64], q: usize) -> u64 {
    latencies.sort_unstable();
    latencies[(latencies.len() * q).div_ceil(100) - 1]
}

/// Gate: with no faults, and no backup refusing a prepare for lack of
/// room, the primary sends each prepare to exactly one replica (its count
/// of prepare messages sent), and every replica still
/// executes every request. Directly, it sends each to every backup at least
/// once. The
/// commit latency at the median and the p99 of both are printed: the
/// simulator's numbers, not real hardware's.
#[test]
fn with_no_faults_the_primary_sends_each_prepare_to_one_replica() {
    let pool = MessagePool::new(POOL);
    for replicas in [3, 5] {
        let mut latencies = [Vec::new(), Vec::new()];
        for seed in 0..SEEDS {
            for (k, direct) in [false, true].into_iter().enumerate() {
                let faults = Faults {
                    direct,
                    ..Faults::NONE
                };
                let outcome = group(seed, replicas, faults, &pool);
                let prepared = outcome.prepared[0];
                assert_eq!(prepared, REQUESTS, "seed {seed}");
                // Directly, a heartbeat also resends a prepare still on its way.
                if direct {
                    assert!(outcome.primary_prepares >= (u64::from(replicas) - 1) * prepared);
                } else if outcome.refused == 0 {
                    assert_eq!(outcome.primary_prepares, prepared, "seed {seed}");
                }
                for (r, executed) in outcome.executed.iter().enumerate() {
                    assert_eq!(executed.len() as u64, REQUESTS, "seed {seed} replica {r}");
                }
                latencies[k].extend(outcome.commit_latencies.iter().map(|&(_, l)| l));
            }
        }
        let [ring, direct] = &mut latencies;
        eprintln!(
            "{replicas} replicas, commit latency over {} ops, ring / direct: median {} / {} ns, \
             p99 {} / {} ns",
            ring.len(),
            quantile(ring, 50),
            quantile(direct, 50),
            quantile(ring, 99),
            quantile(direct, 99),
        );
    }
}

/// Gate: with one member of the ring down, whichever it is, commits go on
/// and the commit latency p99 at the primary rises over the healthy ring's
/// by at most the fallback timeout, [`RING_FALLBACK_TICKS`] ticks: the
/// primary sends a prepare the ring did not bring to a quorum directly.
/// The other live replicas execute every request too, those after the
/// member down by the fallback or by repair.
#[test]
fn with_one_ring_member_down_commits_go_on_within_the_fallback() {
    let pool = MessagePool::new(POOL);
    let fallback = u64::from(RING_FALLBACK_TICKS) * TICK;
    for replicas in [3u8, 5] {
        let mut healthy = Vec::new();
        let mut down = vec![Vec::new(); usize::from(replicas)];
        for seed in 0..SEEDS {
            let outcome = group(seed, replicas, Faults::NONE, &pool);
            healthy.extend(outcome.commit_latencies.iter().map(|&(_, l)| l));
            for member in 1..replicas {
                let faults = Faults {
                    cut_off: 1 << member,
                    ..Faults::NONE
                };
                let outcome = group(seed, replicas, faults, &pool);
                for (r, executed) in outcome.executed.iter().enumerate() {
                    let expected = if r == usize::from(member) {
                        0
                    } else {
                        REQUESTS
                    };
                    assert_eq!(executed.len() as u64, expected, "seed {seed} replica {r}");
                }
                let latencies = outcome.commit_latencies.iter().map(|&(_, l)| l);
                down[usize::from(member)].extend(latencies);
            }
        }
        let healthy = quantile(&mut healthy, 99);
        for (member, latencies) in down.iter_mut().enumerate().skip(1) {
            assert_eq!(latencies.len() as u64, SEEDS * REQUESTS);
            let p99 = quantile(latencies, 99);
            eprintln!(
                "{replicas} replicas, member {member} down: commit latency p99 {p99} ns, \
                 healthy {healthy} ns, fallback {fallback} ns"
            );
            assert!(
                p99 <= healthy + fallback,
                "{replicas} replicas, member {member} down: p99 {p99} ns, healthy {healthy} ns"
            );
        }
    }
}

/// Gate 1's count: in fault-free runs, with the grid and without, the runs
/// in which a backup refused a prepare for lack of room, and in those the
/// primary's prepare sends per op, by ring and directly on the same seeds.
/// A refused prepare comes again by repair or by the fallback (T2.2.2's
/// backpressure). `GATE1_SEEDS` sets the seeds per configuration, as a
/// count or as a range `a..b` so long counts can run in parts (16 by
/// default); the raw sums printed add up across parts.
#[test]
fn fault_free_runs_with_a_refusal_are_counted() {
    let pool = MessagePool::new(2 * POOL);
    let var = std::env::var("GATE1_SEEDS").unwrap_or_default();
    let seeds = match var.split_once("..") {
        Some((a, b)) => a.parse().expect("GATE1_SEEDS")..b.parse().expect("GATE1_SEEDS"),
        None => 0..var.parse().unwrap_or(SEEDS),
    };
    for grid in [false, true] {
        for replicas in [3u8, 5] {
            let (mut refusing, mut prepared, mut ring, mut direct) = (0u64, 0, 0, 0);
            for seed in seeds.clone() {
                let faults = Faults {
                    grid,
                    ..Faults::NONE
                };
                let outcome = group(seed, replicas, faults, &pool);
                if outcome.refused == 0 {
                    continue;
                }
                refusing += 1;
                prepared += outcome.prepared[0];
                ring += outcome.primary_prepares;
                let faults = Faults {
                    direct: true,
                    ..faults
                };
                direct += group(seed, replicas, faults, &pool).primary_prepares;
            }
            let per_op = |sent: u64| sent as f64 / prepared.max(1) as f64;
            eprintln!(
                "{replicas} replicas, grid {grid}: {refusing} of {} fault-free runs had a \
                 refusal; in those the primary sent {:.3} prepares per op by ring, {:.3} directly \
                 (seeds {seeds:?}: {ring} and {direct} sends for {prepared} ops)",
                seeds.end - seeds.start,
                per_op(ring),
                per_op(direct),
            );
        }
    }
}
