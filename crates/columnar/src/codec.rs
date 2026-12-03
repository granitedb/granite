//! Lightweight codecs for one column's values in a chunk (document 01
//! section 4, Level-dependent encoding): plain, fixed-width, frame of
//! reference with bit-packing, and dictionary. Every one reads the value at
//! a row index without decoding the others.
//!
//! A column chunk holds `rows` values of `width` bytes each, as document 03
//! section 2.2 stores them. Encoded, it is a codec id (`u8`), the codec's
//! parameters, then its data:
//!
//! - 0, plain: the values, one after another.
//! - 1, fixed-width: bytes per value k (`u8`, at most 8), the reference
//!   (`width` bytes), then each value minus the reference in k bytes.
//! - 2, frame of reference with bit-packing: bits per value b (`u8`, at most
//!   64), the reference (`width` bytes), then each value minus the reference
//!   in b bits.
//! - 3, dictionary: the number of entries d (`u32`, at most `rows`, at least
//!   1 unless `rows` is 0), the distinct values in ascending byte order, then
//!   each value's index in the entries in b bits, b the fewest that hold
//!   d - 1.
//!
//! Codecs 1 and 2 take a value as an unsigned integer of `width` bytes, at
//! most 16, little-endian, and subtract modulo 2^(8 width). The reference
//! starts the shortest arc of that circle that holds every value, so small
//! signed values pack as well as small unsigned ones without knowing the
//! type. Packed fields are little-endian: field i starts at bit i b, the low
//! bits first.
//!
//! The codec of a column chunk is the one whose encoding is shortest, the
//! lower id on a tie: a pure function of the values.

use crate::part::Error;
use std::cell::Cell;

/// A codec's id, as stored.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Codec {
    Plain = 0,
    FixedWidth = 1,
    FrameOfReference = 2,
    Dictionary = 3,
}

/// Every codec, in id order.
pub const CODECS: [Codec; 4] = [
    Codec::Plain,
    Codec::FixedWidth,
    Codec::FrameOfReference,
    Codec::Dictionary,
];

/// The widest value codecs 1 and 2 take.
pub const INTEGER_WIDTH_MAX: usize = 16;
/// The most bits of a packed field.
const BITS_MAX: u32 = 64;

/// A little-endian integer of at most 16 bytes.
fn load(bytes: &[u8]) -> u128 {
    let mut b = [0; 16];
    b[..bytes.len()].copy_from_slice(bytes);
    u128::from_le_bytes(b)
}

/// The integers of `width` bytes, as a mask.
fn mask(width: usize) -> u128 {
    u128::MAX >> (128 - 8 * width)
}

/// The fewest bits that hold `x`.
fn bits(x: u128) -> u32 {
    128 - x.leading_zeros()
}

/// Bytes of `n` fields of `bits` bits.
fn packed(n: usize, bits: u32) -> usize {
    (n * bits as usize).div_ceil(8)
}

/// The reference of codecs 1 and 2 and the bits of the largest difference
/// from it, for values of `width` bytes, at most 16.
fn frame(values: &[u8], width: usize) -> (u128, u32) {
    let m = mask(width);
    let mut v: Vec<u128> = values.chunks(width).map(load).collect();
    v.sort_unstable();
    v.dedup();
    let (Some(&first), Some(&last)) = (v.first(), v.last()) else {
        return (0, 0);
    };
    // The widest gap between neighbours on the circle, the one that wraps
    // around first; the arc that holds every value starts after it.
    let (mut gap, mut reference) = (first.wrapping_sub(last) & m, first);
    for w in v.windows(2) {
        if w[1] - w[0] > gap {
            (gap, reference) = (w[1] - w[0], w[1]);
        }
    }
    let span = v.iter().map(|&x| x.wrapping_sub(reference) & m).max();
    (reference, bits(span.expect("a value")))
}

/// The distinct values, in ascending byte order.
fn entries(values: &[u8], width: usize) -> Vec<&[u8]> {
    let mut d: Vec<&[u8]> = values.chunks(width).collect();
    d.sort_unstable();
    d.dedup();
    d
}

/// Bits of a dictionary index for `d` entries.
fn index_bits(d: usize) -> u32 {
    bits(d.saturating_sub(1) as u128)
}

/// Appends `fields`, each of `bits` bits, packed.
fn pack(out: &mut Vec<u8>, fields: impl Iterator<Item = u64>, bits: u32) {
    let (mut acc, mut have) = (0u128, 0);
    for f in fields {
        assert!(bits == 64 || f >> bits == 0);
        acc |= u128::from(f) << have;
        have += bits;
        while have >= 8 {
            out.push(acc as u8);
            (acc, have) = (acc >> 8, have - 8);
        }
    }
    if have > 0 {
        out.push(acc as u8);
    }
}

/// What the choice and the encoders need to know of a column chunk.
struct Analysis<'v> {
    rows: usize,
    width: usize,
    /// Reference and bits of codecs 1 and 2, if the values are integers.
    frame: Option<(u128, u32)>,
    entries: Vec<&'v [u8]>,
}

impl<'v> Analysis<'v> {
    fn new(values: &'v [u8], width: usize) -> Analysis<'v> {
        assert!(width > 0 && values.len().is_multiple_of(width));
        Analysis {
            rows: values.len() / width,
            width,
            frame: (width <= INTEGER_WIDTH_MAX).then(|| frame(values, width)),
            entries: entries(values, width),
        }
    }

    /// Bits per field of `codec`, if it can encode the values.
    fn bits(&self, codec: Codec) -> Option<u32> {
        let bits = match codec {
            Codec::Plain => 8 * self.width as u32,
            Codec::FixedWidth => self.frame?.1.div_ceil(8) * 8,
            Codec::FrameOfReference => self.frame?.1,
            Codec::Dictionary => index_bits(self.entries.len()),
        };
        (codec == Codec::Plain || bits <= BITS_MAX).then_some(bits)
    }

    /// Bytes of the values encoded with `codec`, if it can encode them.
    fn size(&self, codec: Codec) -> Option<usize> {
        let data = packed(self.rows, self.bits(codec)?);
        Some(match codec {
            Codec::Plain => 1 + data,
            Codec::FixedWidth | Codec::FrameOfReference => 2 + self.width + data,
            Codec::Dictionary => 5 + self.entries.len() * self.width + data,
        })
    }

    fn write(&self, codec: Codec, values: &[u8], out: &mut Vec<u8>) {
        let (start, size) = (out.len(), self.size(codec).expect("a codec that applies"));
        let bits = self.bits(codec).expect("a codec that applies");
        let w = self.width;
        out.push(codec as u8);
        match codec {
            Codec::Plain => out.extend_from_slice(values),
            Codec::FixedWidth | Codec::FrameOfReference => {
                let (reference, _) = self.frame.expect("integers");
                out.push(if codec == Codec::FixedWidth {
                    bits / 8
                } else {
                    bits
                } as u8);
                out.extend_from_slice(&reference.to_le_bytes()[..w]);
                let delta = |v| (load(v).wrapping_sub(reference) & mask(w)) as u64;
                pack(out, values.chunks(w).map(delta), bits);
            }
            Codec::Dictionary => {
                out.extend_from_slice(&(self.entries.len() as u32).to_le_bytes());
                self.entries.iter().for_each(|e| out.extend_from_slice(e));
                let index = |v| self.entries.binary_search(&v).expect("an entry") as u64;
                pack(out, values.chunks(w).map(index), bits);
            }
        }
        assert_eq!(out.len() - start, size);
    }
}

/// Appends `values`, of `width` bytes each, encoded with the codec the rule
/// picks, and returns it.
pub fn encode(values: &[u8], width: usize, out: &mut Vec<u8>) -> Codec {
    let a = Analysis::new(values, width);
    let codec = CODECS
        .into_iter()
        .filter_map(|c| Some((a.size(c)?, c)))
        .min()
        .expect("plain applies")
        .1;
    a.write(codec, values, out);
    codec
}

/// Appends `values`, of `width` bytes each, encoded with `codec`, or returns
/// false if it cannot encode them: codecs 1 and 2 need values of at most 16
/// bytes that differ from the reference by at most 64 bits.
pub fn encode_as(codec: Codec, values: &[u8], width: usize, out: &mut Vec<u8>) -> bool {
    let a = Analysis::new(values, width);
    let applies = a.size(codec).is_some();
    if applies {
        a.write(codec, values, out);
    }
    applies
}

/// An encoded column chunk, its parameters checked, ready to read a value
/// at any row or all of them. It counts the bytes of the chunk it reads.
pub struct Column<'a> {
    codec: Codec,
    rows: usize,
    width: usize,
    /// Bits per field of the data: per value, or per dictionary index.
    bits: u32,
    reference: u128,
    dictionary: &'a [u8],
    data: &'a [u8],
    touched: Cell<usize>,
}

impl<'a> Column<'a> {
    /// Reads the parameters of a column chunk of `rows` values of `width`
    /// bytes at the start of `bytes`, and returns it and its length. Bytes
    /// after it are not read.
    pub fn parse(bytes: &'a [u8], rows: usize, width: usize) -> Result<(Column<'a>, usize), Error> {
        assert!(width > 0);
        let mut at = 0usize;
        let mut take = |n: Option<usize>| {
            let field = n
                .and_then(|n| bytes.get(at..at.checked_add(n)?))
                .ok_or(Error::Corrupt("a column chunk inside its bytes"))?;
            at += field.len();
            Ok::<_, Error>(field)
        };
        let id = take(Some(1))?[0];
        let codec = *CODECS
            .get(usize::from(id))
            .ok_or(Error::Corrupt("a known codec"))?;
        let (mut reference, mut dictionary) = (0, &bytes[..0]);
        let bits = match codec {
            Codec::Plain => {
                u32::try_from(8 * width).map_err(|_| Error::Corrupt("a value width"))?
            }
            Codec::FixedWidth | Codec::FrameOfReference => {
                let p = u32::from(take(Some(1))?[0]);
                let bits = if codec == Codec::FixedWidth { 8 * p } else { p };
                if width > INTEGER_WIDTH_MAX || bits > BITS_MAX {
                    return Err(Error::Corrupt("an integer codec's width and bits"));
                }
                reference = load(take(Some(width))?);
                bits
            }
            Codec::Dictionary => {
                let d = u32::from_le_bytes(take(Some(4))?.try_into().expect("4 bytes")) as usize;
                if d > rows || (d == 0) != (rows == 0) {
                    return Err(Error::Corrupt("dictionary entries, 1 to the rows"));
                }
                dictionary = take(d.checked_mul(width))?;
                index_bits(d)
            }
        };
        let data = take(rows.checked_mul(bits as usize).map(|b| b.div_ceil(8)))?;
        // The dictionary is counted as its entries are read.
        let header = at - data.len() - dictionary.len();
        let column = Column {
            codec,
            rows,
            width,
            bits,
            reference,
            dictionary,
            data,
            touched: Cell::new(header),
        };
        Ok((column, at))
    }

    pub fn codec(&self) -> Codec {
        self.codec
    }

    /// Bytes of the chunk read so far: the parameters and what each read
    /// of a value took.
    pub fn touched(&self) -> usize {
        self.touched.get()
    }

    /// `len` bytes of `from` at `start`, counted.
    fn read(&self, from: &'a [u8], start: usize, len: usize) -> &'a [u8] {
        self.touched.set(self.touched.get() + len);
        &from[start..start + len]
    }

    /// Field `i` of the data.
    fn field(&self, i: usize) -> u64 {
        if self.bits == 0 {
            return 0;
        }
        let bit = i * self.bits as usize;
        let start = bit / 8;
        let end = (bit + self.bits as usize).div_ceil(8);
        let v = load(self.read(self.data, start, end - start)) >> (bit % 8);
        (v & (u128::MAX >> (128 - self.bits))) as u64
    }

    /// Writes the value at row `i` into `out`, `width` bytes.
    pub fn get(&self, i: usize, out: &mut [u8]) -> Result<(), Error> {
        assert!(i < self.rows && out.len() == self.width);
        let w = self.width;
        match self.codec {
            Codec::Plain => out.copy_from_slice(self.read(self.data, i * w, w)),
            Codec::FixedWidth | Codec::FrameOfReference => {
                let v = self.reference.wrapping_add(u128::from(self.field(i)));
                out.copy_from_slice(&v.to_le_bytes()[..w]);
            }
            Codec::Dictionary => {
                let index = self.field(i) as usize;
                if index >= self.dictionary.len() / w {
                    return Err(Error::Corrupt("a dictionary index names an entry"));
                }
                out.copy_from_slice(self.read(self.dictionary, index * w, w));
            }
        }
        Ok(())
    }

    /// Appends every value, `rows` times `width` bytes. The caller bounds
    /// `rows`: a chunk of equal values holds no data bytes at all.
    pub fn decode(&self, out: &mut Vec<u8>) -> Result<(), Error> {
        if self.codec == Codec::Plain {
            out.extend_from_slice(self.read(self.data, 0, self.data.len()));
            return Ok(());
        }
        let start = out.len();
        out.resize(start + self.rows * self.width, 0);
        for (i, value) in out[start..].chunks_mut(self.width).enumerate() {
            self.get(i, value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reference_starts_the_shortest_arc() {
        // -1, 0 and 1 as i8: the arc from 0xff.
        assert_eq!(frame(&[0xff, 0, 1], 1), (0xff, 2));
        assert_eq!(frame(&[5, 9, 7], 1), (5, 3));
        assert_eq!(frame(&[], 2), (0, 0));
        assert_eq!(frame(&[3; 32], 16), (u128::from_le_bytes([3; 16]), 0));
        let ends = [u128::MAX.to_le_bytes(), 0u128.to_le_bytes()].concat();
        assert_eq!(frame(&ends, 16), (u128::MAX, 1));
    }

    #[test]
    fn fields_pack_low_bits_first() {
        let mut out = Vec::new();
        pack(&mut out, [1, 2, 3, 0x1f].into_iter(), 5);
        assert_eq!(out, [0b0100_0001, 0b1000_1100, 0b0000_1111]);
        let mut out = Vec::new();
        pack(&mut out, [u64::MAX, 1].into_iter(), 64);
        assert_eq!(out, [[0xff; 8], [1, 0, 0, 0, 0, 0, 0, 0]].concat());
    }
}
