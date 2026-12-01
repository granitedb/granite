//! The part reader over corrupted blocks: `Header::decode` and
//! `Header::rows` never panic, and refuse what they cannot read with a typed
//! `Error`.
//!
//! The first 8 input bytes seed a small random part: a layout, 1 to 8
//! columns of 1 to 15 bytes or now and then up to 2,000, 1 to 300 rows
//! with keys of up to 9, 65 or 528 bytes, and a level. The rest are edits of six
//! bytes: a block (`u8`, modulo the part's blocks, 0 the header), an offset
//! in it (`u32`, little-endian, modulo the content size) and a mask to xor
//! there. The part is read as edited, and again after every ordinal index
//! entry that names a chunk inside a data block gets that chunk's checksum,
//! so that the checks behind the checksums are reached too.

#![no_main]

use granite_base::checksum::checksum;
use granite_columnar::part::{CONTENT_SIZE, Header, Layout, Schema, write};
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
    let columns = 1 + rng.next_u64() % 8;
    // Now and then a wide column, so a single-column group needs several
    // chunks and the data several blocks.
    let widths: Vec<u16> = (0..columns)
        .map(|_| match rng.next_u64() % 16 {
            0 => 1 + (rng.next_u64() % 2_000) as u16,
            n => n as u16,
        })
        .collect();
    let layout = match rng.next_u64() % 3 {
        0 => Layout::Row,
        1 => Layout::Columnar,
        _ => Layout::Groups(
            vec![
                (0..columns as u16).step_by(2).collect(),
                (1..columns as u16).step_by(2).collect(),
            ]
            .into_iter()
            .filter(|g: &Vec<u16>| !g.is_empty())
            .collect(),
        ),
    };
    let schema = Schema::new(rng.next_u64(), &widths, layout);
    // Long keys make several key chunks.
    let key_max = [8, 64, 527][rng.next_u64() as usize % 3];
    let rows: Vec<(Vec<u8>, Vec<u8>)> = (0..1 + rng.next_u64() % 300)
        .map(|i| {
            let mut key = (i as u16).to_be_bytes().to_vec();
            key.extend((0..rng.next_u64() % key_max).map(|_| rng.next_u64() as u8));
            (
                key,
                (0..schema.width()).map(|_| rng.next_u64() as u8).collect(),
            )
        })
        .collect();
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
