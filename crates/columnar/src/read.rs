//! Reading one chunk of a part through the grid (document 01 section 4,
//! Read paths): only the sectors that hold the chunk, checked against the
//! checksum of its ordinal index entry; if they fail, the whole block,
//! checked by the grid against its reference. If that fails too, the block
//! needs repair and the read returns [`Error::Repair`], never the bytes.

use crate::part::{Entry, Error, Header};
use granite_base::checksum::checksum;
use granite_io::message_pool::Message;
use granite_io::{Full, Storage};
use granite_storage::grid::{BlockType, Event, Grid, HEADER_SIZE, Reference, sectors};
use std::ops::Range;

/// The read of one chunk, from its first submit to its result.
pub struct ChunkRead {
    entry: Entry,
    reference: Reference,
    /// The chunk's sectors failed, so the whole block is read.
    whole: bool,
}

impl ChunkRead {
    /// The read of the chunk `entry` names, an entry of the part `header`
    /// describes; [`Header::entry`] checked it.
    pub fn new(header: &Header, entry: Entry) -> ChunkRead {
        ChunkRead {
            entry,
            reference: header.blocks[entry.block as usize],
            whole: false,
        }
    }

    /// Where the chunk starts in its block, header included.
    fn start(&self) -> usize {
        HEADER_SIZE + self.entry.offset as usize
    }

    /// Submits the next read into `buffer`: the chunk's sectors, or the
    /// whole block once they failed.
    pub fn submit<S: Storage>(
        &self,
        grid: &mut Grid,
        io: &mut S,
        buffer: Message,
    ) -> Result<(), Full<Message>> {
        if self.whole {
            grid.read(io, self.reference, BlockType::PartData, buffer)
        } else {
            let (start, length) = (self.start(), self.entry.length as usize);
            grid.read_chunk(
                io,
                self.reference,
                start,
                length,
                self.entry.checksum,
                buffer,
            )
        }
    }

    /// Takes the grid's event for the read submitted last. Returns the
    /// buffer and where in it the chunk is, checked against its entry; or
    /// `None` when the chunk's sectors failed, and the caller submits again
    /// to read the whole block; or [`Error::Repair`] when the whole block
    /// failed too.
    pub fn complete(&mut self, event: Event) -> Result<Option<(Message, Range<usize>)>, Error> {
        let (start, length) = (self.start(), self.entry.length as usize);
        match event {
            Event::Chunk { reference, result } if !self.whole && reference == self.reference => {
                let Ok(buffer) = result else {
                    self.whole = true;
                    return Ok(None);
                };
                let at = start - sectors(start, length).start;
                Ok(Some((buffer, at..at + length)))
            }
            Event::Read { reference, result } if self.whole && reference == self.reference => {
                let block = result.map_err(|_| Error::Repair(reference))?;
                // The block is the one written, so a chunk that disagrees
                // with its entry was written so: no copy repairs it.
                if checksum(&block.bytes()[start..start + length]) != self.entry.checksum {
                    return Err(Error::Checksum);
                }
                Ok(Some((block, start..start + length)))
            }
            _ => panic!("the event of the read submitted"),
        }
    }
}
