//! Partial block reads (T1.3.8) over a damaged device: a chunk read hands a
//! decoder only the chunk's bytes as written, never others, and returns
//! them whenever the device can still give them.
//!
//! The first 8 input bytes seed a small random part (`part_common.rs`),
//! written through the grid to an in-memory device. The next byte gives
//! what the first two device reads of each chunk read suffer (bits 0-1 and
//! 2-3: none, an error, or a read `n` sectors away), the next `n`. The rest
//! are edits of six bytes to the device: a block (`u8`, modulo the part's
//! blocks), an offset in it (`u32`, little-endian, modulo the block size,
//! header included) and a mask to xor there. Then every chunk of the part
//! is read. The oracle compares bytes, independently of the checksums: a
//! chunk returned must equal the chunk written; one whose sectors are intact
//! and read cleanly must be returned after one read of only its sectors;
//! one whose block is intact and whose second read is clean must be
//! returned; anything else is `Error::Repair` naming the block.

#![no_main]

#[path = "part_common.rs"]
mod common;
#[path = "../../crates/columnar/tests/common/device.rs"]
mod device;

use device::{Fault, entries, install, read};
use granite_columnar::part::{Error, write};
use granite_io::memory::SplitMix64;
use granite_io::message_pool::MessagePool;
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE, sectors};
use libfuzzer_sys::fuzz_target;

fn fault(bits: u8, n: u8) -> Option<Fault> {
    match bits & 3 {
        1 => Some(Fault::Error),
        2 => Some(Fault::Misdirect(u64::from(n))),
        _ => None,
    }
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 10 {
        return;
    }
    let mut rng = SplitMix64(u64::from_le_bytes(data[..8].try_into().unwrap()));
    let (schema, rows) = common::random_part(&mut rng);
    let borrowed: Vec<(&[u8], &[u8])> = rows.iter().map(|(k, v)| (&k[..], &v[..])).collect();
    let mut part = write(&schema, (rng.next_u64() % 7) as u8, &borrowed).unwrap();
    let pool = MessagePool::new(2);
    let (mut device, mut grid) = install(&mut part, &pool);
    let written = device.zone.clone();
    let faults = [fault(data[8], data[9]), fault(data[8] >> 2, data[9])];

    for edit in data[10..].chunks_exact(6) {
        let block = usize::from(edit[0]) % part.blocks.len();
        let offset = u32::from_le_bytes(edit[1..5].try_into().unwrap()) as usize % BLOCK_SIZE;
        device.zone[block * BLOCK_SIZE + offset] ^= edit[5];
    }

    let header = &part.header;
    let entries = entries(&part);
    // The group of each entry, the key chunks as `None`.
    let groups = std::iter::repeat_n(None, header.key_chunks as usize).chain(
        header
            .chunks
            .iter()
            .enumerate()
            .flat_map(|(g, &n)| std::iter::repeat_n(Some(g), n as usize)),
    );
    for (e, group) in entries.into_iter().zip(groups) {
        let block = e.block as usize * BLOCK_SIZE;
        let start = HEADER_SIZE + e.offset as usize;
        let chunk = block + start..block + start + e.length as usize;
        let range = sectors(start, e.length as usize);
        let range = block + range.start..block + range.end;
        let blocks = block..block + BLOCK_SIZE;

        device.reads.clear();
        device.faults = faults.iter().copied().collect();
        let result = read(&mut device, &mut grid, &pool, header, e);
        let returned = result.is_ok();
        match result {
            Ok((buffer, at)) => {
                let bytes = &buffer.bytes()[at];
                // The assertion of the gate: what reaches a decoder is the
                // chunk as written, byte for byte.
                assert_eq!(
                    bytes,
                    &written[chunk.clone()],
                    "a chunk read returned other bytes"
                );
                if let Some(g) = group {
                    for &c in &header.schema.groups[g] {
                        let values = header.column(g, c, e.rows, bytes).unwrap();
                        let mut value = Vec::new();
                        for r in 0..e.rows as usize {
                            value.clear();
                            values.get(r, &mut value).unwrap();
                        }
                    }
                }
            }
            Err(Error::Repair(r)) => assert_eq!(r, header.blocks[e.block as usize]),
            Err(error) => panic!("an intact index entry led to {error:?}"),
        }
        let reads = device.reads.len();
        if faults[0].is_none() && device.zone[chunk.clone()] == written[chunk.clone()] {
            assert!(
                returned && reads == 1,
                "an intact chunk read cleanly is read once"
            );
            assert_eq!(
                device.reads[0].0 as usize, range.start,
                "from its first sector"
            );
            assert_eq!(device.reads[0].1 as usize, range.len(), "to its last");
        } else if faults[1].is_none() && device.zone[blocks.clone()] == written[blocks.clone()] {
            // A misdirected first read may land on the same bytes and pass.
            assert!(returned, "an intact block read cleanly is returned");
        }
        assert!(reads <= 2);
    }
});
