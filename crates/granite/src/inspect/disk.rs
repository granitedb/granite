//! Read-only access to a data file: a [`Source`] of its bytes, and [`Disk`],
//! the [`Storage`] the storage crate's readers take, over it. `Disk` has no
//! write path: its writes, fsyncs and growths stop the process.
#![expect(
    clippy::disallowed_types,
    reason = "an offline tool that opens a data file read-only; no replicated code runs here"
)]

use std::collections::VecDeque;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use granite_base::constants::FORMAT;
use granite_io::message_pool::{MESSAGE_SIZE, Message};
use granite_io::{Completion, Full, Storage, StorageError, Tag, Zone};
use granite_storage::layout::{Extent, file_size, zones};

/// The bytes of a data file.
pub trait Source {
    /// Bytes in the file.
    fn len(&self) -> u64;
    /// Fills `buffer` from `offset`, which lies inside the file.
    fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()>;
    /// Whether `len` bytes from `offset` are all zero.
    fn zero(&self, offset: u64, len: u64) -> io::Result<bool> {
        const CHUNK: u64 = FORMAT.message_size_max;
        static ZEROS: [u8; CHUNK as usize] = [0; CHUNK as usize];
        let mut buffer = vec![0; CHUNK as usize];
        let mut at = offset;
        while at < offset + len {
            let n = (offset + len - at).min(CHUNK) as usize;
            self.read(at, &mut buffer[..n])?;
            // One comparison, which is a memcmp, not a loop over bytes.
            if buffer[..n] != ZEROS[..n] {
                return Ok(false);
            }
            at += n as u64;
        }
        Ok(true)
    }
}

/// A data file opened read-only.
pub struct FileSource {
    file: File,
    len: u64,
}

impl FileSource {
    /// Opens `path` for reading only: the tool cannot write through it.
    pub fn open(path: &Path) -> io::Result<FileSource> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(FileSource { file, len })
    }
}

impl Source for FileSource {
    fn len(&self) -> u64 {
        self.len
    }

    fn read(&self, offset: u64, buffer: &mut [u8]) -> io::Result<()> {
        self.file.read_exact_at(buffer, offset)
    }
}

/// The zones of a file of `len` bytes: the fixed zones and as many whole
/// growth steps of grid as it holds, and the bytes after them, or `None`
/// when the file is shorter than the fixed zones.
pub fn layout(len: u64) -> Option<([Extent; 4], u64)> {
    let grid = len.checked_sub(file_size(0))?;
    let steps = grid / FORMAT.grid_growth_step * FORMAT.grid_growth_step;
    Some((zones(steps), grid - steps))
}

/// A data file as the storage crate reads it, read-only. A read completes
/// at once and its completion waits for [`Disk::poll`].
pub struct Disk<'a> {
    source: &'a dyn Source,
    zones: [Extent; 4],
    done: VecDeque<Completion>,
}

impl<'a> Disk<'a> {
    /// The file `source`, whose zones are `zones`.
    pub fn new(source: &'a dyn Source, zones: [Extent; 4]) -> Disk<'a> {
        assert!(zones[Zone::Grid as usize].end() <= source.len());
        Disk {
            source,
            zones,
            done: VecDeque::new(),
        }
    }

    pub fn source(&self) -> &'a dyn Source {
        self.source
    }

    pub fn zone(&self, zone: Zone) -> Extent {
        self.zones[zone as usize]
    }

    /// The completion of the oldest read not yet polled.
    pub fn poll(&mut self) -> Completion {
        self.done.pop_front().expect("a read in flight")
    }
}

impl Storage for Disk<'_> {
    fn size(&self, zone: Zone) -> u64 {
        self.zones[zone as usize].size
    }

    fn read(
        &mut self,
        tag: Tag,
        zone: Zone,
        offset: u64,
        len: u32,
        mut buffer: Message,
    ) -> Result<(), Full<Message>> {
        let extent = self.zones[zone as usize];
        let sector = FORMAT.sector_size;
        assert!(offset.is_multiple_of(sector) && u64::from(len).is_multiple_of(sector));
        assert!(len > 0 && len as usize <= MESSAGE_SIZE);
        assert!(
            offset + u64::from(len) <= extent.size,
            "range inside the zone"
        );
        let bytes = buffer.bytes_mut().expect("a read buffer is not shared");
        let result = self
            .source
            .read(extent.offset + offset, &mut bytes[..len as usize])
            .map_err(|_| StorageError);
        self.done.push_back(Completion::Read {
            tag,
            buffer,
            result,
        });
        Ok(())
    }

    fn write(&mut self, _: Tag, _: Zone, _: u64, _: u32, _: Message) -> Result<(), Full<Message>> {
        unreachable!("the inspector never writes");
    }

    fn fsync(&mut self, _: Tag) -> Result<(), Full<()>> {
        unreachable!("the inspector never writes");
    }

    fn grow_grid(&mut self, _: Tag, _: u64) -> Result<(), Full<()>> {
        unreachable!("the inspector never writes");
    }
}
