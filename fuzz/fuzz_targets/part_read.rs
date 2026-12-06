//! The part reader over corrupted blocks: `Header::decode` and
//! `Header::rows` never panic, and refuse what they cannot read with a typed
//! `Error`.
//!
//! The first 8 input bytes seed a small random part (`part_common.rs`) and
//! its level. The rest are edits of six bytes: a block (`u8`, modulo the
//! part's blocks, 0 the header), an offset in it (`u32`, little-endian,
//! modulo the content size) and a mask to xor there. The part is read as
//! edited, and again after every ordinal index entry that names a chunk
//! inside a data block gets that chunk's checksum, so that the checks
//! behind the checksums are reached too.

#![no_main]

#[path = "part_common.rs"]
mod common;

use granite_base::checksum::checksum;
use granite_columnar::part::{CONTENT_SIZE, Header, write};
use granite_io::memory::SplitMix64;
use granite_storage::grid::Reference;
use libfuzzer_sys::fuzz_target;

fn read(blocks: &[Vec<u8>]) -> Option<Header> {
    let header = Header::decode(&blocks[0]).ok()?;
    if header.blocks.len() == blocks.len() - 1 {
        let parts: Vec<&[u8]> = blocks[1..].iter().map(|b| &b[..]).collect();
        let _ = header.rows(&parts, &[]);
    }
    Some(header)
}

fuzz_target!(|data: &[u8]| {
    if data.len() < 8 {
        return;
    }
    let mut rng = SplitMix64(u64::from_le_bytes(data[..8].try_into().unwrap()));
    let (schema, rows) = common::random_part(&mut rng);
    let borrowed: Vec<(&[u8], &[u8])> = rows.iter().map(|(k, v)| (&k[..], &v[..])).collect();
    let mut part = write(&schema, (rng.next_u64() % 7) as u8, &borrowed).unwrap();
    part.header.blocks = (1..=part.blocks.len() as u64)
        .zip(&part.blocks)
        .map(|(address, b)| Reference {
            address,
            checksum: checksum(b),
        })
        .collect();
    let mut blocks = vec![part.header.encode()];
    blocks.extend(part.blocks);

    for edit in data[8..].chunks_exact(6) {
        let block = usize::from(edit[0]) % blocks.len();
        let offset = u32::from_le_bytes(edit[1..5].try_into().unwrap()) as usize % CONTENT_SIZE;
        blocks[block][offset] ^= edit[5];
    }
    let Some(header) = read(&blocks) else { return };
    if header.blocks.len() != blocks.len() - 1 {
        return;
    }
    for k in 0..header.entries() {
        let (at, offset) = header.place(k);
        if let Ok(e) = header.entry(k, &blocks[1 + at]) {
            let start = e.offset as usize;
            let sum = checksum(&blocks[1 + e.block as usize][start..start + e.length as usize]);
            blocks[1 + at][offset + 24..offset + 40].copy_from_slice(&sum.to_le_bytes());
        }
    }
    read(&blocks);
});
