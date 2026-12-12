//! The primary-key filter of a part (document 01 section 4, Primary-key
//! filter, version 1): a blocked bloom filter of 64-byte lines, about 10
//! bits per key. A key's hash picks one line and sets 6 bits in it, so a
//! query reads one line, one cache line of a 64-byte-aligned block, and
//! allocates nothing.
//!
//! The hash is the format's 128-bit checksum ([`checksum`], decision 0002)
//! of the key. Its high 64 bits pick the line, by multiply and shift; its
//! low 32 bits pick the 6 bits, each the top 9 bits of a 32-bit value that
//! starts as those bits and is multiplied by `0x9e37_79b9` after each. Bit
//! `b` of a line is bit `b mod 8` of its byte `b div 8`. Nothing depends on
//! the platform's byte order or word size.

use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;

use crate::part::CONTENT_SIZE;

/// Bytes of a line.
pub const LINE: usize = 64;
/// Bits set per key, all in one line.
pub const PROBES: usize = 6;
/// Bits of filter per key, before the line count is rounded up: the format
/// constant, 10.
pub const BITS_PER_KEY: u64 = FORMAT.filter_bits_per_key;
/// Where a filter block's first line starts in its content: 32 bytes in,
/// which with the block's 32-byte grid header puts each line at a multiple
/// of 64 bytes in the block, one cache line of a 64-byte-aligned block.
pub const LINES_START: usize = 32;
/// Lines in a filter block.
pub const LINES_PER_BLOCK: usize = (CONTENT_SIZE - LINES_START) / LINE;

const _: () = assert!(LINES_START + LINES_PER_BLOCK * LINE == CONTENT_SIZE);

/// One line of the filter.
pub type Line = [u8; LINE];

/// The hash of `key` that the filter takes.
pub fn hash(key: &[u8]) -> u128 {
    checksum(key)
}

/// Lines of the filter of `keys` keys: [`BITS_PER_KEY`] a key, rounded up
/// to whole lines, at least 1.
pub fn lines(keys: u64) -> u64 {
    keys.saturating_mul(BITS_PER_KEY)
        .div_ceil(LINE as u64 * 8)
        .max(1)
}

/// The line, of `lines`, that holds the bits of `hash`.
pub fn line(hash: u128, lines: u64) -> u64 {
    assert!(lines > 0);
    (((hash >> 64) * u128::from(lines)) >> 64) as u64
}

/// The bits of `hash` in its line, each from 0 to 511.
fn bits(hash: u128) -> impl Iterator<Item = usize> {
    std::iter::successors(Some(hash as u32), |x| Some(x.wrapping_mul(0x9e37_79b9)))
        .take(PROBES)
        .map(|x| (x >> 23) as usize)
}

/// Sets the bits of `hash` in its line.
pub fn insert(line: &mut Line, hash: u128) {
    bits(hash).for_each(|b| line[b / 8] |= 1 << (b % 8));
}

/// Whether the key of `hash` may be in the filter whose line for it is
/// `line`: false only if it is not.
pub fn contains(line: &Line, hash: u128) -> bool {
    bits(hash).all(|b| line[b / 8] & 1 << (b % 8) != 0)
}

/// The filter of the keys of `hashes`, `lines` lines.
pub fn build(hashes: impl IntoIterator<Item = u128>, lines: u64) -> Vec<Line> {
    let mut filter = vec![[0; LINE]; usize::try_from(lines).expect("lines in memory")];
    for h in hashes {
        insert(&mut filter[line(h, lines) as usize], h);
    }
    filter
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_layout_is_the_one_document_01_gives() {
        assert_eq!((LINES_PER_BLOCK, BITS_PER_KEY), (2_047, 10));
        let bits = LINE as u64 * 8; // a line's bits: 5 lines hold 256 keys
        assert_eq!((lines(0), lines(1)), (1, 1));
        assert_eq!((lines(bits / 2), lines(bits / 2 + 1)), (5, 6));
        assert_eq!(lines(u64::MAX), u64::MAX / bits + 1);
        assert_eq!(line(u128::MAX, 7), 6);
        assert_eq!(line(u128::from(u64::MAX), 7), 0);
    }

    /// The bits of one key: 6, from the spec's arithmetic.
    #[test]
    fn a_key_sets_the_bits_the_spec_gives() {
        let h: u128 = 0x8000_0001;
        let mut x = 0x8000_0001u32;
        let mut want = [0u8; LINE];
        for _ in 0..PROBES {
            let b = (x >> 23) as usize;
            want[b / 8] |= 1 << (b % 8);
            x = x.wrapping_mul(0x9e37_79b9);
        }
        let mut line = [0; LINE];
        insert(&mut line, h);
        assert_eq!(line, want);
        assert_eq!(want[32], 1, "the first bit is 256");
        assert!(contains(&line, h));
        assert!(!contains(&[0; LINE], h));
    }
}
