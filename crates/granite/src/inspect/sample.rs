//! The sample data file the inspector's tests read, and the generator that
//! writes it from a fixed seed through the storage and LSM crates' own write
//! paths: `granite format`'s superblock, then [`OPS`] ops, each appended to
//! the log and inserted into one of two trees, a flush every [`INTERVAL`]
//! ops and a checkpoint every [`CHECKPOINT`]. The last ops are in the log
//! only, after the last checkpoint.
//!
//! A data file is mostly zeros (its log alone is 1 GiB), so the committed
//! file, `tests/data/sample.sectors`, holds only its sectors that are not:
//! the file's length (`u64`), then each such sector in order as its index
//! (`u64`) and its 4,096 bytes, little-endian.
//!
//! After a change to a format the inspector reads, regenerate the sample and
//! the expected outputs with `GRANITE_REGENERATE=1 cargo test -p granite`.

use std::collections::BTreeMap;
use std::io;
use std::mem::offset_of;

use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header, VERSION};
use granite_columnar::codec::{Kind, Type};
use granite_columnar::part::{Layout, Schema};
use granite_io::memory::{Hub, Memory, SplitMix64};
use granite_io::message_pool::{MESSAGE_SIZE, Message, MessagePool};
use granite_io::{Completion, Io, Peer, Storage, Zone};
use granite_lsm::checkpoint::{self, Checkpoint};
use granite_lsm::compaction::Io as Step;
use granite_lsm::manifest::Manifest;
use granite_lsm::tree::Tree;
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, Reference};
use granite_storage::growth::GridSize;
use granite_storage::layout::{file_size, zone_sizes, zones};
use granite_storage::superblock::{self, Identity, Record, Superblock, VsrState};
use granite_storage::wal::{self, Wal};

use super::disk::Source;

pub const SEED: u64 = 0x7337_3200;
pub const IDENTITY: Identity = Identity {
    cluster: 0x6772_616e_6974_6500,
    group: 7,
    replica: 2,
};
pub const OPS: u64 = 19;
pub const INTERVAL: u64 = 4;
pub const CHECKPOINT: u64 = 8;
const TREES: u32 = 2;
/// The parent of op 1.
const ROOT: u128 = 0x5eed;
const SECTOR: usize = FORMAT.sector_size as usize;
const HEADER: usize = FORMAT.header_size as usize;
const GRID_TAG: u64 = 1 << 40;
const WAL_TAG: u64 = 1 << 32;
const SUPERBLOCK_TAG: u64 = 9;
const OTHER_TAG: u64 = 8;

/// The schema of the trees' rows: the op (`u64`) and a Bytes value of up
/// to 64 bytes, each in a group of its own, as `_ts` is.
pub fn schema() -> Schema {
    let bytes = Type {
        kind: Kind::Bytes(64),
        nullable: false,
    };
    Schema::new(0, &[Type::fixed(8), bytes], Layout::Columnar)
}

/// A data file held as its sectors that are not zero.
#[derive(Clone, PartialEq, Eq)]
pub struct Image {
    pub len: u64,
    pub sectors: BTreeMap<u64, Vec<u8>>,
}

impl Image {
    pub fn encode(&self) -> Vec<u8> {
        let mut out = self.len.to_le_bytes().to_vec();
        for (index, sector) in &self.sectors {
            out.extend_from_slice(&index.to_le_bytes());
            out.extend_from_slice(sector);
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> Image {
        let len = u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"));
        let sectors = bytes[8..]
            .chunks(8 + SECTOR)
            .map(|record| {
                assert_eq!(record.len(), 8 + SECTOR, "whole sectors");
                let index = u64::from_le_bytes(record[..8].try_into().expect("8 bytes"));
                (index, record[8..].to_vec())
            })
            .collect();
        Image { len, sectors }
    }

    /// Flips bit `bit` of the file.
    pub fn flip(&mut self, bit: u64) {
        assert!(bit < self.len * 8);
        let byte = bit / 8;
        let sector = self
            .sectors
            .entry(byte / SECTOR as u64)
            .or_insert_with(|| vec![0; SECTOR]);
        sector[(byte % SECTOR as u64) as usize] ^= 1 << (bit % 8);
    }
}

impl Source for Image {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        assert!(offset + buffer.len() as u64 <= self.len);
        buffer.fill(0);
        let end = offset + buffer.len() as u64;
        let first = offset / SECTOR as u64;
        for (&index, sector) in self.sectors.range(first..end.div_ceil(SECTOR as u64)) {
            let start = (index * SECTOR as u64).max(offset);
            let stop = ((index + 1) * SECTOR as u64).min(end);
            let from = (start - index * SECTOR as u64) as usize;
            let to = (start - offset) as usize;
            let n = (stop - start) as usize;
            buffer[to..to + n].copy_from_slice(&sector[from..from + n]);
        }
        Ok(())
    }

    fn zero(&self, offset: u64, len: u64) -> io::Result<bool> {
        let first = offset / SECTOR as u64;
        let last = (offset + len).div_ceil(SECTOR as u64);
        for (&index, sector) in self.sectors.range(first..last) {
            let start = (index * SECTOR as u64).max(offset) - index * SECTOR as u64;
            let stop = ((index + 1) * SECTOR as u64).min(offset + len) - index * SECTOR as u64;
            if sector[start as usize..stop as usize]
                .iter()
                .any(|&b| b != 0)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

/// The committed sample.
pub fn committed() -> Image {
    Image::decode(&std::fs::read(path()).expect("the committed sample"))
}

pub fn path() -> String {
    concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/sample.sectors").to_string()
}

/// A replica's data file and its shard, on an in-memory disk, as the sample
/// writes them; each I/O is waited for before the next.
struct Writer<'a> {
    io: Memory,
    pool: &'a MessagePool,
    grid: Grid,
    set: FreeSet,
    superblock: Superblock,
    wal: Wal,
    manifest: Manifest,
    trees: Vec<Tree>,
}

impl Writer<'_> {
    fn completion(&mut self) -> Completion {
        self.io.poll().expect("an operation in flight")
    }

    fn write(&mut self, address: u64, kind: BlockType, block: Message) -> Reference {
        let reference = self
            .grid
            .write(&mut self.io, address, kind, block)
            .expect("room");
        let completion = self.completion();
        assert!(matches!(
            self.grid.complete(completion),
            Event::Written { .. }
        ));
        reference
    }

    fn append(&mut self, prepare: Message) {
        let op = Header::decode(prepare.bytes()).expect("a prepare").op.get();
        self.wal.append(&mut self.io, prepare).expect("room");
        let mut appended = false;
        while !appended {
            let completion = self.completion();
            self.wal.complete(&mut self.io, completion, |event| {
                appended |= matches!(event, wal::Event::Appended { op: o } if o == op);
            });
        }
    }

    fn flush(&mut self) {
        for t in 0..self.trees.len() {
            loop {
                let mut block = self.pool.acquire().expect("a buffer");
                let bytes = &mut block.bytes_mut().expect("unshared")[..BLOCK_SIZE];
                match self.trees[t].step(&mut self.set, bytes) {
                    None => break,
                    Some(Step::Chunk) => {}
                    Some(Step::Write(address, kind)) => {
                        let reference = self.write(address, kind, block);
                        self.trees[t].written(reference);
                    }
                    Some(Step::Read(..)) => unreachable!("a flush reads nothing"),
                }
            }
        }
    }

    fn checkpoint(&mut self, op: u64) {
        let mut checkpoint = Checkpoint::start(&mut self.manifest, &mut self.set).expect("room");
        loop {
            let mut block = self.pool.acquire().expect("a buffer");
            let content = &mut block.bytes_mut().expect("unshared")[HEADER_SIZE..BLOCK_SIZE];
            match checkpoint.step(&mut self.manifest, &mut self.set, content) {
                None => return,
                Some(checkpoint::Io::Work) => {}
                Some(checkpoint::Io::Write(address, kind)) => {
                    let reference = self.write(address, kind, block);
                    checkpoint.written(&mut self.manifest, reference);
                }
                Some(checkpoint::Io::Sync) => {
                    self.io.fsync(OTHER_TAG).expect("room");
                    assert!(matches!(self.completion(), Completion::Fsync { .. }));
                    checkpoint.synced();
                }
                Some(checkpoint::Io::Superblock(roots)) => {
                    let sequence = self.superblock.record().expect("open").sequence + 1;
                    let record = Record {
                        identity: IDENTITY,
                        sequence,
                        vsr: VsrState {
                            commit_op: op,
                            checkpoint_op: op,
                            ..VsrState::default()
                        },
                        checkpoint: roots,
                    };
                    self.superblock.update(&mut self.io, record);
                    loop {
                        let completion = self.completion();
                        if let Some(result) = self.superblock.complete(&mut self.io, completion) {
                            result.expect("an update succeeds");
                            break;
                        }
                        self.superblock.resume(&mut self.io);
                    }
                    checkpoint.committed();
                    self.wal.checkpointed(op);
                }
            }
        }
    }

    /// The disk's sectors that are not zero.
    fn image(&mut self) -> Image {
        let zeros = [0; SECTOR];
        let grid = self.io.size(Zone::Grid);
        let mut sectors = BTreeMap::new();
        for (zone, extent) in Zone::ALL.into_iter().zip(zones(grid)) {
            let mut offset = 0;
            while offset < extent.size {
                let len = (extent.size - offset).min(MESSAGE_SIZE as u64) as u32;
                let buffer = self.pool.acquire().expect("a buffer");
                self.io
                    .read(OTHER_TAG, zone, offset, len, buffer)
                    .expect("room");
                let Completion::Read { buffer, .. } = self.completion() else {
                    panic!("a read");
                };
                for (i, sector) in buffer.bytes()[..len as usize].chunks(SECTOR).enumerate() {
                    if sector != zeros {
                        let at = (extent.offset + offset) / SECTOR as u64 + i as u64;
                        sectors.insert(at, sector.to_vec());
                    }
                }
                offset += u64::from(len);
            }
        }
        Image {
            len: file_size(grid),
            sectors,
        }
    }
}

/// Op `op`'s prepare, chained to `parent`, with `body`.
pub fn prepare(pool: &MessagePool, op: u64, parent: u128, body: &[u8]) -> Message {
    let mut message = pool.acquire().expect("a buffer");
    let bytes = message.bytes_mut().expect("unshared");
    let size = HEADER + body.len();
    bytes[..size.next_multiple_of(SECTOR)].fill(0);
    let mut put = |at: usize, field: &[u8]| bytes[at..at + field.len()].copy_from_slice(field);
    put(offset_of!(Header, command), &[Command::Prepare as u8]);
    put(offset_of!(Header, version), &[VERSION]);
    put(offset_of!(Header, op), &op.to_le_bytes());
    put(offset_of!(Header, parent), &parent.to_le_bytes());
    put(offset_of!(Header, size), &(size as u32).to_le_bytes());
    put(
        offset_of!(Header, checksum_body),
        &checksum(body).to_le_bytes(),
    );
    put(HEADER, body);
    let sum = checksum(&bytes[offset_of!(Header, checksum_body)..HEADER]);
    bytes[..16].copy_from_slice(&sum.to_le_bytes());
    assert!(Header::decode(bytes).is_ok(), "a valid header");
    message
}

/// Writes the sample.
pub fn generate() -> Image {
    let pool = MessagePool::new(8);
    let hub = Hub::new();
    let mut io = Memory::new(&hub, Peer(0), zone_sizes(0), 4, SEED);
    // As `granite format` writes it.
    let zone = superblock::format(IDENTITY);
    let mut buffer = pool.acquire().expect("a buffer");
    buffer.bytes_mut().expect("unshared")[..zone.len()].copy_from_slice(&zone);
    io.write(OTHER_TAG, Zone::Superblock, 0, zone.len() as u32, buffer)
        .expect("room");
    assert!(matches!(io.poll(), Some(Completion::Write { .. })));

    let mut wal = Wal::new(WAL_TAG, pool.acquire().expect("a buffer"), 0, ROOT);
    wal.checkpointed(0);
    let mut writer = Writer {
        io,
        pool: &pool,
        grid: Grid::new(GRID_TAG, 1),
        set: FreeSet::new(GridSize::new(0, FORMAT.grid_growth_step)),
        superblock: Superblock::formatted(
            IDENTITY,
            SUPERBLOCK_TAG,
            pool.acquire().expect("a buffer"),
        ),
        wal,
        manifest: Manifest::new(100),
        trees: (0..TREES)
            .map(|id| Tree::new(id, schema(), 50_000, INTERVAL, 1_000))
            .collect(),
    };
    let mut random = SplitMix64(SEED);
    let mut parent = ROOT;
    for op in 1..=OPS {
        if let Some(size) = writer.set.growth() {
            writer.io.grow_grid(OTHER_TAG, size).expect("room");
            assert!(matches!(writer.completion(), Completion::Grown { .. }));
            writer.set.grown();
        }
        let mut body = Vec::new();
        let mut rows = Vec::new();
        for _ in 0..1 + random.next_u64() % 3 {
            let tree = (random.next_u64() % u64::from(TREES)) as usize;
            let key = (random.next_u64() % 32).to_be_bytes();
            let value = vec![op as u8; 8 + (random.next_u64() % 32) as usize];
            body.push(tree as u8);
            body.extend_from_slice(&key);
            body.extend_from_slice(&value);
            rows.push((tree, key, value));
        }
        let prepare = prepare(&pool, op, parent, &body);
        parent = Header::decode(prepare.bytes())
            .expect("valid")
            .checksum
            .get();
        writer.append(prepare);
        for (tree, key, value) in rows {
            let mut row = Vec::new();
            schema().table_row(&[Some(&op.to_le_bytes()), Some(&value)], &mut row);
            writer.trees[tree].insert(&key, &row, op).expect("room");
        }
        if op.is_multiple_of(INTERVAL) {
            writer.flush();
            // Every tree gives its reservations back before any reserves.
            for tree in &mut writer.trees {
                tree.beat_install(op, &mut writer.set, &mut writer.manifest)
                    .expect("room");
            }
            for tree in &mut writer.trees {
                tree.beat_reserve(op, &mut writer.set, &writer.manifest)
                    .expect("room");
            }
        }
        if op.is_multiple_of(CHECKPOINT) {
            writer.flush();
            for tree in &mut writer.trees {
                tree.finish(&mut writer.set, &mut writer.manifest)
                    .expect("room");
            }
            writer.checkpoint(op);
        }
    }
    writer.image()
}
