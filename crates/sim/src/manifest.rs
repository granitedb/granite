//! The manifest on a simulated disk (T1.2.2): a [`Store`] that writes a
//! manifest's log and the free set at each checkpoint, through the grid,
//! fsyncs, then commits the superblock's references, and reads them back;
//! and the `manifest` scenario of the seed runner, which crashes it.
//!
//! Each seed runs [`OPS`] ops of random part changes, a checkpoint every
//! [`INTERVAL`], once without a crash to count the steps at which a crash
//! may come (every block write submitted or completed, the fsync, the
//! superblock commit and the point after it), then again with a crash at a
//! step drawn from the seed, tearing the writes in flight. The checker: the
//! manifest loaded after recovery equals the one at the last durable
//! checkpoint, its log's blocks are acquired in the recovered free set, and
//! after replaying the ops since that checkpoint the manifest, and its
//! reload from disk, equal the run without a crash.
//!
//! Injected bugs: a log rewrite that keeps the old root, so the new log
//! chains to the released blocks, fails seed 0 with "block 5: Mismatch";
//! a loader that lets a part's oldest entry decide instead of its newest
//! fails seed 0 with "a part overlaps another in level 5 of tree 0".

use granite_base::constants::FORMAT;
use granite_io::memory::SplitMix64;
use granite_io::message_pool::{Message, MessagePool};
use granite_io::{Completion, Full, Storage, Tag};
use granite_lsm::manifest::{KEY_SIZE_MAX, LEVELS, Loader, Manifest, Part};
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{
    BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, ReadError, Reference,
};
use granite_storage::growth::GridSize;

use crate::Scheduler;
use crate::runner::{Event as LogEvent, Failure, Log, POOL, Scenario};
use crate::storage::{Disk, Faults, Group};

/// The grid's limit: one growth step.
pub const LIMIT: u64 = FORMAT.grid_growth_step;
/// The grid's first tag, and the tags of an fsync and a growth.
const TAG: Tag = 1 << 40;
const FSYNC: Tag = 7;
const GROW: Tag = 8;
/// Grid operations in flight.
const GRID_OPS: u32 = 16;
/// Parts a manifest holds at most.
pub const PARTS_MAX: usize = 4_000;
/// Ops of a seed, and the ops between two checkpoints.
pub const OPS: u64 = 48;
pub const INTERVAL: u64 = 8;

/// The process crashed.
#[derive(Debug)]
pub struct Crashed;

/// What the superblock keeps of the last durable checkpoint, and the
/// manifest it named, for the checker.
#[derive(Clone, Default)]
pub struct Committed {
    pub op: u64,
    pub manifest: Reference,
    pub free_set: Reference,
    pub parts: Vec<Part>,
}

/// A shard's grid on a simulated disk, as far as a manifest needs it. The
/// `flush` scenario (`crate::flush`) writes its parts through it too.
pub struct Store<'a> {
    pub disk: Disk,
    /// The disk's clock, moved on when a completion waits for latency.
    sim: Scheduler<()>,
    limit: u64,
    grid: Grid,
    pub set: FreeSet,
    pool: &'a MessagePool,
    in_flight: u32,
    pub committed: Committed,
    /// Steps taken, and the one at which the process crashes.
    pub steps: u64,
    pub crash_at: u64,
}

impl<'a> Store<'a> {
    /// An empty store on a fresh disk of one replica, with `faults`.
    pub fn new(seed: u64, faults: Faults, pool: &'a MessagePool) -> Store<'a> {
        Store::with_limit(seed, faults, pool, LIMIT)
    }

    /// The same, with a grid of at most `limit` bytes.
    pub fn with_limit(seed: u64, faults: Faults, pool: &'a MessagePool, limit: u64) -> Store<'a> {
        let mut sim = Scheduler::<()>::new(seed, 1);
        let s = FORMAT.sector_size;
        let group = Group::new(1, 1, [s, s, s, 0]);
        Store {
            disk: Disk::new(&group, 0, GRID_OPS as usize + 1, faults, &mut sim),
            sim,
            limit,
            grid: Grid::new(TAG, GRID_OPS),
            set: FreeSet::new(GridSize::new(0, limit)),
            pool,
            in_flight: 0,
            committed: Committed::default(),
            steps: 0,
            crash_at: u64::MAX,
        }
    }

    /// A step at which the process may crash.
    fn step(&mut self) -> Result<(), Crashed> {
        self.steps += 1;
        if self.steps == self.crash_at {
            self.disk.crash();
            return Err(Crashed);
        }
        Ok(())
    }

    /// The next completion, moving the clock on to it when it waits for
    /// latency.
    fn poll(&mut self) -> Completion {
        loop {
            if let Some(completion) = self.disk.poll() {
                return completion;
            }
            let at = self.disk.ready_at().expect("an operation in flight");
            self.sim.schedule(at, ()).expect("room");
            self.sim.step().expect("the wake-up");
        }
    }

    /// Grows the grid when the free set asks to, before an op.
    pub fn grow(&mut self) -> Result<(), Crashed> {
        if let Some(size) = self.set.growth() {
            self.wait()?;
            self.disk.grow_grid(GROW, size).expect("room");
            self.step()?;
            let grown = self.poll();
            assert!(matches!(grown, Completion::Grown { result: Ok(()), .. }));
            self.set.grown();
        }
        Ok(())
    }

    /// Completes one write in flight.
    fn complete(&mut self) -> Result<(), Crashed> {
        self.step()?;
        let completion = self.poll();
        assert!(matches!(
            self.grid.complete(completion),
            Event::Written { .. }
        ));
        self.in_flight -= 1;
        Ok(())
    }

    /// Submits the write of `block`, of `kind`, to `address`, completing
    /// another first when the grid is full.
    pub fn write(
        &mut self,
        address: u64,
        kind: BlockType,
        mut block: Message,
    ) -> Result<Reference, Crashed> {
        loop {
            match self.grid.write(&mut self.disk, address, kind, block) {
                Ok(reference) => {
                    self.in_flight += 1;
                    self.step()?;
                    return Ok(reference);
                }
                Err(Full(back)) => {
                    block = back;
                    self.complete()?;
                }
            }
        }
    }

    /// Completes every write in flight.
    pub fn wait(&mut self) -> Result<(), Crashed> {
        while self.in_flight > 0 {
            self.complete()?;
        }
        Ok(())
    }

    fn buffer(&self) -> Message {
        self.pool.acquire().expect("a buffer")
    }

    /// The checkpoint at `op` (document 01 section 7): the manifest's log
    /// and the free set to grid blocks, an fsync, then the superblock.
    pub fn checkpoint(&mut self, manifest: &mut Manifest, op: u64) -> Result<(), Crashed> {
        let count = manifest
            .checkpoint(&mut self.set)
            .expect("the grid has room");
        for _ in 0..count {
            let mut block = self.buffer();
            let address = manifest.encode(&mut block.bytes_mut().unwrap()[HEADER_SIZE..BLOCK_SIZE]);
            let reference = self.write(address, BlockType::Manifest, block)?;
            manifest.written(reference);
        }
        let count = self.set.checkpoint();
        let mut next = Reference::default();
        for at in (0..count).rev() {
            let mut block = self.buffer();
            let content = &mut block.bytes_mut().unwrap()[HEADER_SIZE..BLOCK_SIZE];
            let address = self.set.encode(at, next, content);
            next = self.write(address, BlockType::FreeSet, block)?;
        }
        self.wait()?;
        self.disk.fsync(FSYNC).expect("room");
        self.step()?;
        assert!(matches!(
            self.poll(),
            Completion::Fsync { result: Ok(()), .. }
        ));
        self.step()?;
        self.committed = Committed {
            op,
            manifest: manifest.root(),
            free_set: next,
            parts: manifest.parts().cloned().collect(),
        };
        self.step()?;
        self.set.checkpoint_durable();
        Ok(())
    }

    /// Reads the block `reference` names, of `kind`, after the writes in
    /// flight, which must not reach the crash step.
    pub fn read(&mut self, reference: Reference, kind: BlockType) -> Result<Message, ReadError> {
        self.wait().expect("no crash before a read");
        let buffer = self.buffer();
        self.grid
            .read(&mut self.disk, reference, kind, buffer)
            .expect("room");
        let completion = self.poll();
        let Event::Read { result, .. } = self.grid.complete(completion) else {
            panic!("a read");
        };
        result
    }

    /// Restarts from the committed checkpoint: a fresh grid, and the free
    /// set it names.
    pub fn recover(&mut self) {
        self.grid = Grid::new(TAG, GRID_OPS);
        self.in_flight = 0;
        self.set = FreeSet::new(GridSize::new(0, self.limit));
        let mut next = self.committed.free_set;
        while next.address != 0 {
            let block = self
                .read(next, BlockType::FreeSet)
                .expect("the free set reads back");
            next = self
                .set
                .decode(next.address, &block.bytes()[HEADER_SIZE..BLOCK_SIZE]);
        }
    }

    /// Loads the manifest whose newest log block is `root`, or returns the
    /// block that failed its read, for repair, and how.
    pub fn load(&mut self, root: Reference) -> Result<Manifest, (Reference, ReadError)> {
        let mut loader = Loader::new(root);
        while let Some(reference) = loader.next() {
            let block = self
                .read(reference, BlockType::Manifest)
                .map_err(|e| (reference, e))?;
            loader.decode(&block.bytes()[HEADER_SIZE..BLOCK_SIZE]);
        }
        Ok(loader.finish(PARTS_MAX))
    }
}

/// Seeds for one op, from a run's seed and the op's number.
pub fn draw(seed: u64, n: u64) -> SplitMix64 {
    SplitMix64(seed ^ n.wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

/// A part named by (`op`, `n`), at a level of its draw unless its range
/// meets a part there, then at level 0. `big` keys are of the largest
/// length, the others of 8 bytes.
pub fn new_part(manifest: &Manifest, random: &mut SplitMix64, op: u64, n: u64, big: bool) -> Part {
    let tree = (random.next_u64() % 3) as u32;
    let [a, b] = [random.next_u64(), random.next_u64()].map(|k| k >> (random.next_u64() % 64));
    let len = if big { KEY_SIZE_MAX } else { 8 };
    let key = |k: u64| {
        let mut key = k.to_be_bytes().to_vec();
        key.resize(len, 0);
        key
    };
    let (key_min, key_max) = (key(a.min(b)), key(a.max(b)));
    let mut level = (random.next_u64() % u64::from(LEVELS)) as u8;
    let mut overlaps = false;
    manifest.for_range(tree, &key_min, &key_max, |p| overlaps |= p.level == level);
    if overlaps {
        level = 0;
    }
    let timestamp_min = op * 100 + n;
    Part {
        tree,
        level,
        key_min,
        key_max,
        timestamp_min,
        timestamp_max: timestamp_min + random.next_u64() % 1_000,
        size: random.next_u64() >> 20,
        header: Reference {
            address: op << 20 | (n + 1),
            checksum: u128::from(random.next_u64()) << 64 | u128::from(random.next_u64()),
        },
    }
}

/// One op of a run: adds and removes parts, mostly a few, sometimes a
/// burst that takes several blocks, and a checkpoint every [`INTERVAL`].
fn op(store: &mut Store, manifest: &mut Manifest, seed: u64, op: u64) -> Result<(), Crashed> {
    store.grow()?;
    let mut random = draw(seed, op);
    let big = seed.is_multiple_of(2);
    let burst = random.next_u64().is_multiple_of(8);
    let adds = if burst {
        120 + random.next_u64() % 200
    } else {
        random.next_u64() % 5
    };
    for n in 0..adds {
        if manifest.len() < PARTS_MAX {
            let part = new_part(manifest, &mut random, op, n, big);
            manifest.add(part).expect("room");
        }
    }
    let mut removes = random.next_u64() % 5;
    if random.next_u64().is_multiple_of(8) {
        removes += manifest.len() as u64 / 2;
    }
    let mut parts: Vec<Part> = manifest.parts().cloned().collect();
    for _ in 0..removes.min(parts.len() as u64) {
        let at = (random.next_u64() % parts.len() as u64) as usize;
        manifest.remove(&parts.swap_remove(at));
    }
    if op.is_multiple_of(INTERVAL) {
        store.checkpoint(manifest, op)?;
    }
    Ok(())
}

fn fail(message: String) -> Failure {
    Failure {
        checker: "manifest",
        message,
    }
}

fn same(a: &Manifest, b: &[Part]) -> bool {
    a.parts().eq(b.iter())
}

/// Runs one seed: see the module's documentation.
pub fn run(seed: u64, log: &mut Log, pool: &MessagePool) -> Result<(), Failure> {
    let faults = Faults {
        torn_writes: true,
        ..Faults::default()
    };
    let mut clean = Store::new(seed, faults, pool);
    let mut expected = Manifest::new(PARTS_MAX);
    for n in 1..=OPS {
        op(&mut clean, &mut expected, seed, n).expect("no crash");
    }
    log.push(clean.steps, LogEvent::Note("steps", clean.steps));
    let mut store = Store::new(seed, faults, pool);
    store.crash_at = 1 + draw(seed, u64::MAX).next_u64() % clean.steps;
    let mut manifest = Manifest::new(PARTS_MAX);
    let crashed = (1..=OPS).find(|&n| op(&mut store, &mut manifest, seed, n).is_err());
    let at = crashed.expect("the crash step is reached");
    log.push(clean.steps + store.steps, LogEvent::Note("crash at op", at));
    for fault in store.disk.faults() {
        log.push(
            clean.steps + store.steps,
            LogEvent::Storage { node: 0, fault },
        );
    }
    store.crash_at = u64::MAX;
    store.recover();
    let committed = store.committed.clone();
    let mut manifest = store.load(committed.manifest).map_err(|(r, e)| {
        fail(format!(
            "block {} of the durable manifest: {e:?}",
            r.address
        ))
    })?;
    log.push(
        clean.steps + store.steps,
        LogEvent::Note("recovered op", committed.op),
    );
    if !same(&manifest, &committed.parts) {
        return Err(fail(format!(
            "the manifest loaded holds {} parts, the checkpoint at op {} {}",
            manifest.len(),
            committed.op,
            committed.parts.len()
        )));
    }
    if let Some(&block) = manifest
        .blocks()
        .iter()
        .find(|&&b| !store.set.is_acquired(b))
    {
        return Err(fail(format!(
            "log block {block} is free in the recovered free set"
        )));
    }
    for n in committed.op + 1..=OPS {
        op(&mut store, &mut manifest, seed, n).expect("no crash");
    }
    if !same(&manifest, &expected.parts().cloned().collect::<Vec<_>>()) {
        return Err(fail(String::from(
            "after replay the manifest differs from the run without a crash",
        )));
    }
    let root = store.committed.manifest;
    let reloaded = store
        .load(root)
        .map_err(|(r, e)| fail(format!("block {}: {e:?}", r.address)))?;
    if !same(&reloaded, &store.committed.parts) || root != clean.committed.manifest {
        return Err(fail(String::from(
            "the final log differs from the run without a crash",
        )));
    }
    log.push(
        clean.steps + store.steps,
        LogEvent::Note("parts", manifest.len() as u64),
    );
    Ok(())
}

pub const SCENARIO: Scenario = Scenario {
    name: "manifest",
    pool: POOL,
    swarm: |seed| {
        let keys = if seed.is_multiple_of(2) {
            "largest"
        } else {
            "8-byte"
        };
        format!("one replica, {keys} keys, a crash with torn writes at a step drawn from the seed")
    },
    run,
};
