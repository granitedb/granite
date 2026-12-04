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
use granite_io::{Completion, Full, Storage, Tag, Zone};
use granite_lsm::checkpoint::{Checkpoint, Io};
use granite_lsm::manifest::{KEY_SIZE_MAX, LEVELS, Loader, Manifest, Part};
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{
    BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, ReadError, Reference,
};
use granite_storage::growth::GridSize;
use granite_storage::layout::zone_sizes;
use granite_storage::superblock::{self, Identity, Record, Superblock, VsrState};
use granite_storage::wal::recovery::Recovery;
use granite_storage::wal::{self, Wal};

use crate::Scheduler;
use crate::runner::{Event as LogEvent, Failure, Log, POOL, Scenario};
use crate::storage::{Disk, Faults, Group};

/// The grid's limit: one growth step.
pub const LIMIT: u64 = FORMAT.grid_growth_step;
/// The grid's first tag, the tags of an fsync, a growth and the superblock,
/// and the log's first.
const TAG: Tag = 1 << 40;
const FSYNC: Tag = 7;
const GROW: Tag = 8;
const SUPERBLOCK: Tag = 9;
const WAL: Tag = 1 << 32;
/// Grid operations in flight.
const GRID_OPS: u32 = 16;
/// The data file's owner.
pub const IDENTITY: Identity = Identity {
    cluster: 1,
    group: 1,
    replica: 0,
};
/// The checksum the first prepare names as its parent.
pub const ROOT: u128 = 0x5eed;
/// Parts a manifest holds at most.
pub const PARTS_MAX: usize = 4_000;
/// Ops of a seed, and the ops between two checkpoints.
pub const OPS: u64 = 48;
pub const INTERVAL: u64 = 8;

/// Where a [`Store`] takes a step, at which the process may crash: its I/O
/// boundaries, by call site. A step is taken before each completion is
/// taken and after each grid write is submitted; what it names is the
/// operation in flight or just submitted.
pub const SITES: [&str; 22] = [
    "growth",
    "flush or compaction write submitted",
    "flush or compaction write completion",
    "WAL",
    "checkpoint: manifest block submitted",
    "checkpoint: free set block submitted",
    "checkpoint: block write completion",
    "checkpoint: fsync submitted",
    "checkpoint: fsync completion",
    "checkpoint: superblock copy 0 write",
    "checkpoint: superblock copy 0 fsync",
    "checkpoint: superblock copy 1 write",
    "checkpoint: superblock copy 1 fsync",
    "checkpoint: superblock copy 2 write",
    "checkpoint: superblock copy 2 fsync",
    "checkpoint: superblock copy 3 write",
    "checkpoint: superblock copy 3 fsync",
    "checkpoint: superblock read back copy 0",
    "checkpoint: superblock read back copy 1",
    "checkpoint: superblock read back copy 2",
    "checkpoint: superblock read back copy 3",
    "checkpoint: superblock committed, released blocks not yet free",
];
const GROWTH: usize = 0;
const WRITE: usize = 1;
const COMPLETION: usize = 2;
const LOG: usize = 3;
/// The first of the checkpoint's sites.
pub const CHECKPOINT: usize = 4;
const MANIFEST_BLOCK: usize = 4;
const FREE_SET_BLOCK: usize = 5;
const BLOCK_COMPLETION: usize = 6;
const SYNC: usize = 7;
const SYNC_COMPLETION: usize = 8;
const SUPERBLOCK_IO: usize = 9;
const COMMITTED: usize = SITES.len() - 1;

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

/// A shard's data file on a simulated disk, formatted: its grid, as far as
/// a manifest needs it, the superblock its checkpoints commit, and the
/// write-ahead log. The `flush` scenario (`crate::flush`) writes its parts
/// through it too.
pub struct Store<'a> {
    pub disk: Disk,
    /// The disk's clock, moved on when a completion waits for latency.
    sim: Scheduler<()>,
    limit: u64,
    grid: Grid,
    pub set: FreeSet,
    superblock: Superblock,
    pub wal: Wal,
    pool: &'a MessagePool,
    in_flight: u32,
    /// The last checkpoint the superblock names, and the one being
    /// committed, which a crash may leave named.
    pub committed: Committed,
    staged: Committed,
    /// Steps taken, the one at which the process crashes, and the site of
    /// the crash.
    pub steps: u64,
    pub crash_at: u64,
    pub crashed: Option<usize>,
    /// Steps taken during a checkpoint, and the site of every step, by
    /// index of [`SITES`].
    pub checkpointing: Vec<u64>,
    pub sites: Vec<u8>,
    in_checkpoint: bool,
}

impl<'a> Store<'a> {
    /// An empty store on a fresh disk of one replica, with `faults`.
    pub fn new(seed: u64, faults: Faults, pool: &'a MessagePool) -> Store<'a> {
        Store::with_limit(seed, faults, pool, LIMIT)
    }

    /// The same, with a grid of at most `limit` bytes.
    pub fn with_limit(seed: u64, faults: Faults, pool: &'a MessagePool, limit: u64) -> Store<'a> {
        let mut sim = Scheduler::<()>::new(seed, 1);
        let group = Group::new(1, 1, zone_sizes(0));
        let disk = Disk::new(&group, 0, GRID_OPS as usize + 4, faults, &mut sim);
        let buffer = || pool.acquire().expect("a buffer");
        let mut store = Store {
            disk,
            sim,
            limit,
            grid: Grid::new(TAG, GRID_OPS),
            set: FreeSet::new(GridSize::new(0, limit)),
            superblock: Superblock::formatted(IDENTITY, SUPERBLOCK, buffer()),
            wal: Wal::new(WAL, buffer(), 0, ROOT),
            pool,
            in_flight: 0,
            committed: Committed::default(),
            staged: Committed::default(),
            steps: 0,
            crash_at: u64::MAX,
            crashed: None,
            checkpointing: Vec::new(),
            sites: Vec::new(),
            in_checkpoint: false,
        };
        // As `granite format` writes it: the checkpoint at op 0.
        store.wal.checkpointed(0);
        let zone = superblock::format(IDENTITY);
        let mut buffer = buffer();
        buffer.bytes_mut().expect("unshared")[..zone.len()].copy_from_slice(&zone);
        let len = u32::try_from(zone.len()).expect("the zone fits a message");
        store
            .disk
            .write(SUPERBLOCK, Zone::Superblock, 0, len, buffer)
            .expect("room");
        assert!(matches!(
            store.poll(),
            Completion::Write { result: Ok(()), .. }
        ));
        store
    }

    /// A step at `site` at which the process may crash.
    fn step(&mut self, site: usize) -> Result<(), Crashed> {
        self.steps += 1;
        self.sites.push(site as u8);
        if self.in_checkpoint {
            self.checkpointing.push(self.steps);
        }
        if self.steps == self.crash_at {
            self.crashed = Some(site);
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

    /// A step at `site`, then the next completion; a grid write's is taken
    /// here and gives `None`.
    fn next(&mut self, site: usize) -> Result<Option<Completion>, Crashed> {
        self.step(site)?;
        let completion = self.poll();
        if !self.grid.owns(completion.tag()) {
            return Ok(Some(completion));
        }
        assert!(matches!(
            self.grid.complete(completion),
            Event::Written { .. }
        ));
        self.in_flight -= 1;
        Ok(None)
    }

    /// Grows the grid when the free set asks to, before an op.
    pub fn grow(&mut self) -> Result<(), Crashed> {
        if let Some(size) = self.set.growth() {
            self.wait()?;
            self.disk.grow_grid(GROW, size).expect("room");
            let grown = self.next(GROWTH)?;
            assert!(matches!(
                grown,
                Some(Completion::Grown { result: Ok(()), .. })
            ));
            self.set.grown();
        }
        Ok(())
    }

    /// Completes one write in flight; nothing else may be in flight.
    fn complete(&mut self) -> Result<(), Crashed> {
        let site = if self.in_checkpoint {
            BLOCK_COMPLETION
        } else {
            COMPLETION
        };
        assert!(self.next(site)?.is_none(), "only grid writes in flight");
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
                    self.step(match kind {
                        BlockType::Manifest => MANIFEST_BLOCK,
                        BlockType::FreeSet => FREE_SET_BLOCK,
                        _ => WRITE,
                    })?;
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

    /// The checkpoint at `op` (document 01 section 7), whose flushes and
    /// compactions are finished or installed: the steps of
    /// [`Checkpoint`], each I/O at its own sites.
    pub fn checkpoint(&mut self, manifest: &mut Manifest, op: u64) -> Result<(), Crashed> {
        let mut checkpoint = Checkpoint::start(manifest, &mut self.set).expect("the grid has room");
        self.in_checkpoint = true;
        let done = self.sequence(&mut checkpoint, manifest, op);
        self.in_checkpoint = false;
        done
    }

    fn sequence(
        &mut self,
        checkpoint: &mut Checkpoint,
        manifest: &mut Manifest,
        op: u64,
    ) -> Result<(), Crashed> {
        loop {
            let mut block = self.buffer();
            let content = &mut block.bytes_mut().expect("unshared")[HEADER_SIZE..BLOCK_SIZE];
            match checkpoint.step(manifest, &mut self.set, content) {
                None => return Ok(()),
                Some(Io::Work) => {}
                Some(Io::Write(address, kind)) => {
                    let reference = self.write(address, kind, block)?;
                    checkpoint.written(manifest, reference);
                }
                Some(Io::Sync) => {
                    self.wait()?;
                    self.disk.fsync(FSYNC).expect("room");
                    self.step(SYNC)?;
                    let synced = self.next(SYNC_COMPLETION)?;
                    assert!(matches!(
                        synced,
                        Some(Completion::Fsync { result: Ok(()), .. })
                    ));
                    checkpoint.synced();
                }
                Some(Io::Superblock(roots)) => {
                    self.staged = Committed {
                        op,
                        manifest: roots.manifest,
                        free_set: roots.free_set,
                        parts: manifest.parts().cloned().collect(),
                    };
                    self.commit(op, roots)?;
                    self.committed = self.staged.clone();
                    self.step(COMMITTED)?;
                    checkpoint.committed();
                    self.wal.checkpointed(op);
                }
            }
        }
    }

    /// Updates the superblock to name the checkpoint at `op`.
    fn commit(&mut self, op: u64, roots: superblock::Checkpoint) -> Result<(), Crashed> {
        let current = self.superblock.record().expect("open");
        let record = Record {
            identity: IDENTITY,
            sequence: current.sequence + 1,
            vsr: VsrState {
                commit_op: op,
                checkpoint_op: op,
                ..VsrState::default()
            },
            checkpoint: roots,
        };
        self.superblock.update(&mut self.disk, record);
        let mut taken = 0;
        loop {
            let site = SUPERBLOCK_IO + taken.min(COMMITTED - SUPERBLOCK_IO - 1);
            let Some(completion) = self.next(site)? else {
                self.superblock.resume(&mut self.disk);
                continue;
            };
            taken += 1;
            if let Some(result) = self.superblock.complete(&mut self.disk, completion) {
                result.expect("an update succeeds");
                return Ok(());
            }
            self.superblock.resume(&mut self.disk);
        }
    }

    /// Appends `prepare` to the log and waits until it is durable: then the
    /// op is acknowledged.
    pub fn append(&mut self, mut prepare: Message) -> Result<(), Crashed> {
        let op = granite_base::header::Header::decode(prepare.bytes())
            .expect("a prepare")
            .op
            .get();
        while let Err(Full(back)) = self.wal.append(&mut self.disk, prepare) {
            prepare = back;
            assert!(self.next(LOG)?.is_none(), "only grid writes in flight");
        }
        let mut appended = false;
        while !appended {
            match self.next(LOG)? {
                None => self.wal.pump(&mut self.disk),
                Some(completion) => self.wal.complete(&mut self.disk, completion, |event| {
                    appended |= matches!(event, wal::Event::Appended { op: o } if o == op);
                }),
            }
        }
        Ok(())
    }

    /// Reads op `op` from the log, which holds it whole.
    pub fn read_prepare(&mut self, op: u64) -> Result<Message, Crashed> {
        let mut buffer = self.buffer();
        loop {
            match self.wal.read(&mut self.disk, op, buffer) {
                Ok(()) => break,
                Err(wal::Refused::Full(back)) => buffer = back,
                Err(wal::Refused::NotPresent) => panic!("the log holds op {op}"),
            }
            assert!(self.next(LOG)?.is_none(), "only grid writes in flight");
        }
        let mut read = None;
        while read.is_none() {
            match self.next(LOG)? {
                None => self.wal.pump(&mut self.disk),
                Some(completion) => self.wal.complete(&mut self.disk, completion, |event| {
                    if let wal::Event::Read { result, .. } = event {
                        read = Some(result.expect("a recovered prepare reads back"));
                    }
                }),
            }
        }
        Ok(read.expect("read"))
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

    /// Restarts from the disk after a crash: opens the superblock, reads
    /// the free set its checkpoint names into a fresh one, and recovers the
    /// log. Returns the log's head: every op up to it is in the log, and
    /// those after the checkpoint are to be replayed.
    pub fn recover(&mut self) -> u64 {
        self.grid = Grid::new(TAG, GRID_OPS);
        self.in_flight = 0;
        self.superblock = Superblock::new(IDENTITY, SUPERBLOCK, self.buffer());
        self.superblock.open(&mut self.disk);
        loop {
            let completion = self.poll();
            if let Some(result) = self.superblock.complete(&mut self.disk, completion) {
                result.expect("the superblock opens");
                break;
            }
            self.superblock.resume(&mut self.disk);
        }
        let record = self.superblock.record().expect("open").clone();
        let named = |c: &Committed| {
            (c.op, c.manifest, c.free_set)
                == (
                    record.vsr.checkpoint_op,
                    record.checkpoint.manifest,
                    record.checkpoint.free_set,
                )
        };
        if named(&self.staged) {
            self.committed = self.staged.clone();
        }
        assert!(named(&self.committed), "the superblock names a checkpoint");

        self.set = FreeSet::new(GridSize::new(0, self.limit));
        let mut next = record.checkpoint.free_set;
        while next.address != 0 {
            let block = self
                .read(next, BlockType::FreeSet)
                .expect("the free set reads back");
            next = self
                .set
                .decode(next.address, &block.bytes()[HEADER_SIZE..BLOCK_SIZE]);
        }

        let mut recovery = Recovery::new(WAL);
        recovery.pump(&mut self.disk, self.pool);
        while !recovery.done() {
            let completion = self.poll();
            recovery.complete(&mut self.disk, self.pool, completion);
        }
        // Crashes alone leave no slot corrupt (document 01, WAL recovery).
        assert!(!recovery.uncertain() && recovery.repairs().next().is_none());
        self.wal = recovery.wal(WAL, self.buffer(), ROOT);
        self.wal.checkpointed(record.vsr.checkpoint_op);
        recovery.head()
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
