//! Grid repair and the scrubber (T2.2.6) under the simulator: the runs of
//! crate::replica with [`Faults::grid`]. Every 16th op a replica executes
//! writes the next grid block, whose content is drawn from the op's digest,
//! so every replica writes the same blocks at the same addresses. The
//! driver reads random blocks each replica wrote, through
//! `Replica::read_block`, until the faults stop, and checks each block
//! returned against what it was written with; the scrubbers read every
//! block. Storage faults hit
//! only the grid: bit flips, lost and misdirected writes, misdirected and
//! failed reads, within the bound of crate::storage.
//!
//! Checked, besides what crate::replica checks: no read returns other
//! content than the block was written with; every read the driver issued
//! has returned the block by the end of the run (a read that fails as
//! unrepairable is issued again); and at the end every live replica's grid
//! holds every block it wrote as written, which after the faults stop only
//! the scrubber and repair can bring about for a block no one reads. With
//! no fault, the replicas' grids are compared each time they have all
//! executed and written the same block, wherever their scrubbers are.

use crate::replica::{self, Faults, ids, run, violation};
use crate::runner::{Event as LogEvent, Failure, Scenario};
use crate::storage;

/// The grid faults: each write and read of the grid suffers one in
/// twenty-five or so.
const GRID: storage::Faults = storage::Faults {
    torn_writes: false,
    bit_flip: 20_000,
    misdirected_write: 20_000,
    lost_write: 20_000,
    misdirected_read: 20_000,
    read_error: 20_000,
    latency: 0,
    latency_max: 0,
};

/// Grid faults, network faults and crashes.
pub const FAULTS: Faults = Faults {
    storage: GRID,
    grid: true,
    // shortcut: a crashed replica stays down, as a restarted one has no grid
    // until checkpoints (T2.2.7) let it open the one on its disk.
    restart: false,
    ..Faults::NETWORK_CRASHES
};

/// The runs of a seed: a group of 3 with no fault, and groups of 3 and 5
/// with grid faults, network faults and crashes.
pub const RUNS: [(u8, Faults, &str); 3] = [
    (
        3,
        Faults {
            grid: true,
            ..Faults::NONE
        },
        "grid, no faults",
    ),
    (3, FAULTS, "grid faults, network faults and crashes"),
    (5, FAULTS, "grid faults, network faults and crashes"),
];

const CHECKER: &str = "grid: reads return what was written, every read finishes, grids whole \
     and identical at the end (invariant 3), and the checks of the replica scenario";

pub const SCENARIO: Scenario = Scenario {
    name: "grid",
    // The replica scenario's, and blocks in flight between replicas.
    pool: 2 * replica::POOL,
    swarm: |seed| {
        let (cluster, group) = ids(seed);
        format!(
            "cluster {cluster:#x}, group {group}; 3 replicas writing grid blocks with no \
             faults, 3 and 5 with grid faults, network faults and crashes"
        )
    },
    run: |seed, log, pool| {
        let (cluster, group) = ids(seed);
        for (replicas, faults, name) in RUNS {
            log.push(0, LogEvent::Note("replicas", u64::from(replicas)));
            let outcome = run(seed, replicas, cluster, group, faults, pool, log);
            if let Some(message) = violation(&outcome, faults) {
                return Err(Failure {
                    checker: CHECKER,
                    message: format!("{replicas} replicas, {name}: {message}"),
                });
            }
        }
        Ok(())
    },
};
