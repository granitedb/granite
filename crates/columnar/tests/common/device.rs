//! A grid zone in memory for chunk reads, shared by tests/chunk_read.rs and
//! fuzz/fuzz_targets/chunk_read.rs: every operation completes at once, every
//! read is recorded, and a read can be made to fail or to read elsewhere.

use granite_base::constants::FORMAT;
use granite_columnar::part::{Entry, Error, Header, Part};
use granite_columnar::read::ChunkRead;
use granite_io::message_pool::{Message, MessagePool};
use granite_io::{Completion, Full, Storage, StorageError, Tag, Zone};
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE};
use std::collections::VecDeque;
use std::ops::Range;

/// What a read suffers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// The device fails the read.
    Error,
    /// The read reads `n` sectors further on, wrapping inside the zone.
    Misdirect(u64),
}

const SECTOR: u64 = FORMAT.sector_size;

pub struct Device {
    /// The grid zone.
    pub zone: Vec<u8>,
    /// Every read, as asked: its offset and length.
    pub reads: Vec<(u64, u32)>,
    /// The faults of the next reads, one taken per read; none when empty.
    pub faults: VecDeque<Option<Fault>>,
    done: VecDeque<Completion>,
}

impl Device {
    pub fn new(blocks: usize) -> Device {
        Device {
            zone: vec![0; blocks * BLOCK_SIZE],
            reads: Vec::new(),
            faults: VecDeque::new(),
            done: VecDeque::new(),
        }
    }

    pub fn poll(&mut self) -> Completion {
        self.done.pop_front().expect("a completion is due")
    }
}

impl Storage for Device {
    fn size(&self, zone: Zone) -> u64 {
        assert_eq!(zone, Zone::Grid);
        self.zone.len() as u64
    }

    fn read(
        &mut self,
        tag: Tag,
        zone: Zone,
        offset: u64,
        len: u32,
        mut buffer: Message,
    ) -> Result<(), Full<Message>> {
        let size = self.size(zone);
        assert!(offset.is_multiple_of(SECTOR) && u64::from(len).is_multiple_of(SECTOR) && len > 0);
        assert!(offset + u64::from(len) <= size, "a read inside the zone");
        self.reads.push((offset, len));
        let (from, result) = match self.faults.pop_front().flatten() {
            None => (offset, Ok(())),
            Some(Fault::Error) => (offset, Err(StorageError)),
            Some(Fault::Misdirect(n)) => (
                (offset + n * SECTOR) % (size - u64::from(len) + SECTOR),
                Ok(()),
            ),
        };
        if result.is_ok() {
            let from = from as usize;
            buffer.bytes_mut().expect("only handle")[..len as usize]
                .copy_from_slice(&self.zone[from..from + len as usize]);
        }
        self.done.push_back(Completion::Read {
            tag,
            buffer,
            result,
        });
        Ok(())
    }

    fn write(
        &mut self,
        tag: Tag,
        zone: Zone,
        offset: u64,
        len: u32,
        buffer: Message,
    ) -> Result<(), Full<Message>> {
        assert!(zone == Zone::Grid && len as usize == BLOCK_SIZE);
        let at = offset as usize;
        self.zone[at..at + BLOCK_SIZE].copy_from_slice(&buffer.bytes()[..BLOCK_SIZE]);
        self.done.push_back(Completion::Write {
            tag,
            buffer,
            result: Ok(()),
        });
        Ok(())
    }

    fn fsync(&mut self, _: Tag) -> Result<(), Full<()>> {
        unreachable!("chunk reads do not fsync")
    }

    fn grow_grid(&mut self, _: Tag, _: u64) -> Result<(), Full<()>> {
        unreachable!("chunk reads do not grow the grid")
    }
}

/// A device holding `part`'s blocks, written through a grid at addresses
/// from 1 as part blocks of part id 1, and the grid; fills the header's
/// references.
pub fn install(part: &mut Part, pool: &MessagePool) -> (Device, Grid) {
    let mut device = Device::new(part.blocks.len());
    let mut grid = Grid::new(100, 1);
    part.header.blocks.clear();
    for (address, content) in (1..).zip(&part.blocks) {
        let mut buffer = pool.acquire().expect("a free buffer");
        let bytes = &mut buffer.bytes_mut().expect("only handle")[..BLOCK_SIZE];
        bytes[HEADER_SIZE..].copy_from_slice(content);
        grid::identify(bytes, 1, address as u32 - 1);
        let reference = grid
            .write(&mut device, address, BlockType::PartData, buffer)
            .expect("room");
        let Event::Written { reference: r } = grid.complete(device.poll()) else {
            panic!("a write completes as a write")
        };
        assert_eq!(r, reference);
        part.header.blocks.push(reference);
    }
    device.reads.clear();
    (device, grid)
}

/// Every entry of the part's ordinal index, from its blocks as written.
pub fn entries(part: &Part) -> Vec<Entry> {
    let h = &part.header;
    (0..h.entries())
        .map(|k| {
            h.entry(k, &part.blocks[h.place(k).0])
                .expect("a valid entry")
        })
        .collect()
}

/// Reads the chunk `entry` names to its end: the buffer and where in it
/// the chunk is.
pub fn read(
    device: &mut Device,
    grid: &mut Grid,
    pool: &MessagePool,
    header: &Header,
    entry: Entry,
) -> Result<(Message, Range<usize>), Error> {
    let mut read = ChunkRead::new(header, entry);
    loop {
        let buffer = pool.acquire().expect("a free buffer");
        read.submit(grid, device, buffer).expect("room");
        if let Some(chunk) = read.complete(grid.complete(device.poll()))? {
            return Ok(chunk);
        }
    }
}
