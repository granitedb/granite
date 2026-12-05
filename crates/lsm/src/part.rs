//! The minimal part a flush writes (document 01 section 3, Flush), until the
//! part format of T1.3.1 replaces it: the rows of a memtable in key order,
//! packed into data blocks, and a header block that lists them.
//!
//! A data block is a part block of the grid: its header holds the part's
//! id ([`id`]) and the block's index, from 0 in key order, not its address.
//! Only the header block holds grid addresses, so a part copied to other
//! addresses needs only its header rewritten ([`relocate`]).
//!
//! Content of a data block, after the grid header, little-endian, every
//! unused byte zero: the row count (`u32`), four zero bytes, then the rows,
//! each a key length (`u16`), a value length (`u32`), the key and the value.
//! A row never spans two blocks.
//!
//! Content of the header block: the part's row count (`u64`), its data
//! block count (`u32`), four zero bytes, then the data blocks' references in
//! key order, each an address (`u64`) and a checksum (`u128`).

use granite_base::checksum::checksum;
use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE, Reference};

use crate::memtable::Memtable;

/// Bytes of a block's content, after its grid header.
pub const CONTENT_SIZE: usize = BLOCK_SIZE - HEADER_SIZE;
/// Where a data block's first row starts.
pub(crate) const ROWS: usize = 8;
/// Bytes of a data block's content that hold rows.
pub const SPACE: usize = CONTENT_SIZE - ROWS;
/// Bytes of a row before its key and value.
pub const ROW: usize = 6;
const REFERENCES: usize = 16;
const REFERENCE: usize = 24;
/// Data blocks a part has at most: as many as its header lists.
pub const DATA_BLOCKS_MAX: usize = (CONTENT_SIZE - REFERENCES) / REFERENCE;
static ZERO: [u8; CONTENT_SIZE] = [0; CONTENT_SIZE];

/// Whether every byte of `bytes`, at most a block's content, is zero; one
/// comparison, not a loop over bytes, which Miri would run byte by byte.
pub(crate) fn zero(bytes: &[u8]) -> bool {
    *bytes == ZERO[..bytes.len()]
}

/// The id of output part `ordinal`, from 0, of level `level` that tree
/// `tree` starts writing at `op`: a flush (level 0, ordinal 0) or a
/// compaction. No two parts a shard writes have the same (tree, op, level,
/// ordinal), and replaying the ops writes the same parts with the same ids,
/// so the id is the same on every replica and unique among the parts of the
/// grid that wrote them; a part moved from another grid keeps its id, which
/// may then equal one of this grid's. It is the low 64 bits of the checksum
/// of the four fields, little-endian.
pub fn id(tree: u32, op: u64, level: u8, ordinal: u32) -> u64 {
    let mut fields = [0; 17];
    fields[..4].copy_from_slice(&tree.to_le_bytes());
    fields[4..12].copy_from_slice(&op.to_le_bytes());
    fields[12] = level;
    fields[13..].copy_from_slice(&ordinal.to_le_bytes());
    checksum(&fields) as u64
}

/// Rewrites the header block `content` of a part whose data blocks were
/// copied, unchanged, to `addresses`, in key order: the only block of a part
/// that a move to other addresses rewrites (document 04 section 2). The
/// data blocks keep their checksums, which do not depend on their place.
pub fn relocate(content: &mut [u8], addresses: &[u64]) {
    let (rows, data) = header(content);
    let data: Vec<Reference> = data
        .zip(addresses)
        .map(|(r, &address)| Reference { address, ..r })
        .collect();
    assert_eq!(data.len(), addresses.len(), "an address per data block");
    encode_header(rows, &data, content);
}

/// Writes into `content` the rows of `memtable` from `node` on, as many as
/// fit, and returns the node after the last written (`0` when every row
/// is written), the rows written and the last row's key.
pub(crate) fn encode_data<'a>(
    memtable: &'a Memtable,
    mut node: usize,
    content: &mut [u8],
) -> (usize, u32, &'a [u8]) {
    assert_eq!(content.len(), CONTENT_SIZE);
    let (mut at, mut rows, mut last) = (ROWS, 0u32, &[][..]);
    while let Some((key, value, next)) = memtable.entry(node) {
        let Some(end) = put(content, at, key, value) else {
            break;
        };
        (at, rows, last, node) = (end, rows + 1, key, next);
    }
    seal(content, rows, at);
    (node, rows, last)
}

/// Writes the row `key`, `value` at `at` of the data block `content` and
/// returns its end, or `None` when it does not fit.
pub(crate) fn put(content: &mut [u8], at: usize, key: &[u8], value: &[u8]) -> Option<usize> {
    let end = at + ROW + key.len() + value.len();
    if end > CONTENT_SIZE {
        return None;
    }
    let key_len = u16::try_from(key.len()).expect("a key length");
    let value_len = u32::try_from(value.len()).expect("a value length");
    content[at..at + 2].copy_from_slice(&key_len.to_le_bytes());
    content[at + 2..at + ROW].copy_from_slice(&value_len.to_le_bytes());
    content[at + ROW..at + ROW + key.len()].copy_from_slice(key);
    content[at + ROW + key.len()..end].copy_from_slice(value);
    Some(end)
}

/// Finishes the data block `content` of `rows` rows, which end at `at`.
pub(crate) fn seal(content: &mut [u8], rows: u32, at: usize) {
    assert!(rows > 0, "a row always fits in an empty block");
    content[..4].copy_from_slice(&rows.to_le_bytes());
    content[4..ROWS].fill(0);
    content[at..].fill(0);
}

/// The row count of the data block `content` and where its first row
/// starts.
pub(crate) fn count(content: &[u8]) -> (u32, usize) {
    assert_eq!(content.len(), CONTENT_SIZE);
    assert!(
        content[4..ROWS].iter().all(|&b| b == 0),
        "zero after the count"
    );
    let count = u32::from_le_bytes(content[..4].try_into().expect("4 bytes"));
    (count, ROWS)
}

/// The key and value of the row at `at` of a data block, and its end.
pub(crate) fn row(content: &[u8], at: usize) -> (&[u8], &[u8], usize) {
    let key = usize::from(u16::from_le_bytes(
        content[at..at + 2].try_into().expect("2"),
    ));
    let value = u32::from_le_bytes(content[at + 2..at + ROW].try_into().expect("4")) as usize;
    let start = at + ROW;
    let end = start + key + value;
    (
        &content[start..start + key],
        &content[start + key..end],
        end,
    )
}

/// Writes into `content` the header of a part of `rows` rows in `data`.
pub(crate) fn encode_header(rows: u64, data: &[Reference], content: &mut [u8]) {
    assert!(content.len() == CONTENT_SIZE && !data.is_empty() && data.len() <= DATA_BLOCKS_MAX);
    content[..8].copy_from_slice(&rows.to_le_bytes());
    content[8..12].copy_from_slice(&(data.len() as u32).to_le_bytes());
    content[12..REFERENCES].fill(0);
    for (i, reference) in data.iter().enumerate() {
        let at = REFERENCES + REFERENCE * i;
        content[at..at + 8].copy_from_slice(&reference.address.to_le_bytes());
        content[at + 8..at + REFERENCE].copy_from_slice(&reference.checksum.to_le_bytes());
    }
    content[REFERENCES + REFERENCE * data.len()..].fill(0);
}

/// The row count and the data blocks of the header block `content`, after
/// its grid header, as the grid verified it.
pub fn header(content: &[u8]) -> (u64, impl Iterator<Item = Reference> + '_) {
    try_header(content).unwrap_or_else(|problem| panic!("{problem}"))
}

/// [`header`], with a malformed header an `Err`, not a panic: for a reader
/// that trusts a file no further than its checksums, such as an offline tool.
pub fn try_header(content: &[u8]) -> Result<(u64, impl Iterator<Item = Reference> + '_), String> {
    assert_eq!(content.len(), CONTENT_SIZE);
    let rows = u64::from_le_bytes(content[..8].try_into().expect("8 bytes"));
    let count = u32::from_le_bytes(content[8..12].try_into().expect("4 bytes")) as usize;
    if !(1..=DATA_BLOCKS_MAX).contains(&count) {
        return Err(format!("{count} data blocks"));
    }
    let end = REFERENCES + REFERENCE * count;
    if !(zero(&content[12..REFERENCES]) && zero(&content[end..])) {
        return Err("zero outside the references".to_string());
    }
    let references = content[REFERENCES..end]
        .chunks(REFERENCE)
        .map(|r| Reference {
            address: u64::from_le_bytes(r[..8].try_into().expect("8 bytes")),
            checksum: u128::from_le_bytes(r[8..].try_into().expect("16 bytes")),
        });
    Ok((rows, references))
}

/// The rows of the data block `content`, after its grid header, as the grid
/// verified it, in key order.
pub fn rows(content: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    try_rows(content).map(|row| row.unwrap_or_else(|problem| panic!("{problem}")))
}

/// [`rows`], with a malformed block an `Err`, the last item, not a panic.
pub fn try_rows(content: &[u8]) -> impl Iterator<Item = Result<(&[u8], &[u8]), String>> {
    assert_eq!(content.len(), CONTENT_SIZE);
    let mut left = u32::from_le_bytes(content[..4].try_into().expect("4 bytes"));
    let mut at = ROWS;
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let problem = if !zero(&content[4..ROWS]) {
            Some("zero after the count".to_string())
        } else if left == 0 {
            (!zero(&content[at..])).then(|| "zero after the rows".to_string())
        } else {
            left -= 1;
            let row = content.get(at..at + ROW).and_then(|h| {
                let key = usize::from(u16::from_le_bytes([h[0], h[1]]));
                let value = u32::from_le_bytes([h[2], h[3], h[4], h[5]]) as usize;
                let start = at + ROW;
                let end = start.checked_add(key)?.checked_add(value)?;
                Some((
                    content.get(start..start + key)?,
                    content.get(start + key..end)?,
                    end,
                ))
            });
            match row {
                Some((key, value, end)) => {
                    at = end;
                    return Some(Ok((key, value)));
                }
                None => Some(format!("the row at byte {at} runs past the block")),
            }
        };
        done = true;
        problem.map(Err)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layout_is_the_one_document_01_gives() {
        assert_eq!((SPACE, DATA_BLOCKS_MAX), (131_032, 5_459));
    }

    /// A malformed header or data block is an `Err`, not a panic.
    #[test]
    fn malformed_blocks_are_errors() {
        let mut content = vec![0; CONTENT_SIZE];
        assert_eq!(try_header(&content).err().as_deref(), Some("0 data blocks"));
        // One row, whose key would run past the block.
        content[0] = 1;
        content[ROWS..ROWS + 2].copy_from_slice(&u16::MAX.to_le_bytes());
        content[ROWS + 2..ROWS + ROW].copy_from_slice(&(SPACE as u32).to_le_bytes());
        let read: Vec<_> = try_rows(&content).collect();
        assert_eq!(read.len(), 1);
        assert!(read[0].is_err());
    }

    #[test]
    fn rows_and_references_round_trip() {
        let mut memtable = Memtable::new(1_000_000);
        for i in 0u32..900 {
            let value = vec![i as u8; (i * 7 % 401) as usize];
            memtable
                .insert(&(i * 37 % 1_000).to_be_bytes(), &value)
                .unwrap();
        }
        let expected: Vec<_> = memtable.iter().collect();
        let (mut content, mut rows, mut node) =
            (vec![0xaa; CONTENT_SIZE], Vec::new(), memtable.first());
        let mut blocks = 0;
        while node != 0 {
            content.fill(0xaa);
            let (next, count, last) = encode_data(&memtable, node, &mut content);
            let decoded: Vec<_> = rows_of(&content);
            assert_eq!(
                (decoded.len(), decoded.last().unwrap().0.as_slice()),
                (count as usize, last)
            );
            rows.extend(decoded);
            (node, blocks) = (next, blocks + 1);
        }
        assert!(blocks > 1);
        let rows: Vec<_> = rows.iter().map(|(k, v)| (&k[..], &v[..])).collect();
        assert_eq!(rows, expected);

        let data: Vec<_> = (1..=DATA_BLOCKS_MAX as u64)
            .map(|a| Reference {
                address: a,
                checksum: u128::from(a) << 64 | 3,
            })
            .collect();
        content.fill(0xaa);
        encode_header(900, &data, &mut content);
        let (count, references) = header(&content);
        assert_eq!((count, references.collect::<Vec<_>>()), (900, data));
    }

    fn rows_of(content: &[u8]) -> Vec<(Vec<u8>, Vec<u8>)> {
        rows(content)
            .map(|(k, v)| (k.to_vec(), v.to_vec()))
            .collect()
    }
}
