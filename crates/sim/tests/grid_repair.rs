//! Gates of T2.2.6 on a simulated group whose state machines write grid
//! blocks (`granite_sim::grid_repair`): a damaged block that nothing reads
//! is found and repaired by the scrubber within one cycle; replicas whose
//! scrubbers are at different places hold byte-identical grids each time
//! they have executed the same ops; and a block no replica holds whole
//! fails its reads with a typed error, never with other bytes. Gate 1 is
//! the seed gate of the `grid` scenario; the wrong block a peer offers is a
//! unit test of `granite_vsr::replica::grid`.

use granite_io::message_pool::MessagePool;
use granite_sim::replica::{
    BLOCK_EVERY, Corrupt, Faults, MILLISECOND, POOL, Plan, REQUESTS, ids, run_plan, violation,
};
use granite_sim::runner::Log;
use granite_vsr::replica::SCRUB_INTERVAL;

const SEEDS: u64 = 8;

/// The grid workload with no fault.
const GRID: Faults = Faults {
    grid: true,
    ..Faults::NONE
};

/// Blocks a run of [`REQUESTS`] writes, and the virtual time a full scrub
/// of them takes.
const BLOCKS: u64 = REQUESTS / BLOCK_EVERY;
const CYCLE: u64 = BLOCKS * SCRUB_INTERVAL;

/// Every request is taken and executed well before this.
const DAMAGE_AT: u64 = 500 * MILLISECOND;

#[test]
fn replicas_with_different_scrub_positions_hold_identical_grids() {
    let pool = MessagePool::new(2 * POOL);
    for seed in 0..SEEDS {
        let (cluster, group) = ids(seed);
        let mut log = Log::new(0);
        let outcome = run_plan(
            seed,
            3,
            cluster,
            group,
            GRID,
            Plan::of(GRID),
            &pool,
            &mut log,
        );
        assert_eq!(violation(&outcome, GRID), None, "seed {seed}");
        // The grids never differed (that would be a violation), when
        // compared after most of the blocks.
        assert!(
            outcome.checkpoints >= BLOCKS / 2,
            "seed {seed}: {}",
            outcome.checkpoints
        );
        assert!(outcome.positions_differ > 0, "seed {seed}");
        assert!(
            outcome.scrub_cycles > 0 && outcome.grid_reads > 0,
            "seed {seed}"
        );
        assert_eq!(
            outcome.scrub_found + outcome.grid_repaired,
            0,
            "seed {seed}"
        );
    }
}

#[test]
fn a_damaged_block_nothing_reads_is_repaired_within_one_scrub_cycle() {
    let pool = MessagePool::new(2 * POOL);
    for seed in 0..SEEDS {
        let (cluster, group) = ids(seed);
        let block = seed % BLOCKS;
        let plan = Plan {
            reads: false,
            corrupt: Some(Corrupt {
                replicas: 0b010,
                at: DAMAGE_AT,
                block,
            }),
            // One cycle, and a tick to answer and write the block back.
            duration: DAMAGE_AT + CYCLE + MILLISECOND,
            ..Plan::of(GRID)
        };
        let mut log = Log::new(0);
        let outcome = run_plan(seed, 3, cluster, group, GRID, plan, &pool, &mut log);
        // The grids are checked whole at the end.
        assert_eq!(
            violation(&outcome, GRID),
            None,
            "seed {seed}, block {block}"
        );
        assert_eq!(outcome.grid_reads, 0);
        assert_eq!(
            (outcome.scrub_found, outcome.grid_repaired),
            (1, 1),
            "seed {seed}"
        );
    }
}

#[test]
fn a_block_no_replica_holds_whole_fails_its_reads_with_a_typed_error() {
    let pool = MessagePool::new(2 * POOL);
    for seed in 0..SEEDS {
        let (cluster, group) = ids(seed);
        let plan = Plan {
            corrupt: Some(Corrupt {
                replicas: 0b111,
                at: DAMAGE_AT,
                block: 0,
            }),
            ..Plan::of(GRID)
        };
        let mut log = Log::new(0);
        let outcome = run_plan(seed, 3, cluster, group, GRID, plan, &pool, &mut log);
        // No read returned other bytes than the block was written with.
        assert_eq!(outcome.broken, None, "seed {seed}");
        assert!(outcome.unrepairable_reads > 0, "seed {seed}");
        // Each replica's scrubber found it, and reported it unrepairable.
        assert!(outcome.grid_unrepairable >= 3, "seed {seed}");
        assert_eq!(outcome.grid_repaired, 0, "seed {seed}");
        assert!(outcome.grid_damaged.is_some(), "seed {seed}");
    }
}
