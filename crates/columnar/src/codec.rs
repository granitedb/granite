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
//!
//! Nullable and variable-length columns ([`Type`]) are made of such column
//! chunks: a nullable column is a validity chunk, each row's flag (1 byte, 1
//! present, 0 null), before the chunk of its values, where a null's value
//! is zero; a String or Bytes column is a chunk of each value's end offset
//! in its contents (`u32`), then the contents, the values one after
//! another. [`Values`] reads one value of any of them at a row.

use crate::part::{Error, Refused};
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

/// Buffers the encoders reuse: once they are as large as the largest chunk,
/// encoding allocates nothing.
#[derive(Default)]
pub struct Scratch {
    /// The values as integers, sorted, for codecs 1 and 2.
    ints: Vec<u128>,
    /// The rows of the distinct values, in ascending byte order.
    order: Vec<u32>,
    /// A column chunk's validity flags and its values or offsets.
    flags: Vec<u8>,
    data: Vec<u8>,
}

impl Scratch {
    /// Buffers for chunks of at most `rows` values and `bytes` bytes of
    /// values or offsets.
    pub fn with_capacity(rows: usize, bytes: usize) -> Scratch {
        Scratch {
            ints: Vec::with_capacity(rows),
            order: Vec::with_capacity(rows),
            flags: Vec::with_capacity(rows),
            data: Vec::with_capacity(bytes),
        }
    }
}

/// The reference of codecs 1 and 2 and the bits of the largest difference
/// from it, for values of `width` bytes, at most 16.
fn frame(values: &[u8], width: usize, v: &mut Vec<u128>) -> (u128, u32) {
    let m = mask(width);
    v.clear();
    v.extend(values.chunks(width).map(load));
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

/// The rows of the distinct values, one row each, in ascending byte order.
fn entries(values: &[u8], width: usize, order: &mut Vec<u32>) {
    let value = |i: &u32| &values[*i as usize * width..][..width];
    order.clear();
    order.extend(0..(values.len() / width) as u32);
    order.sort_unstable_by(|a, b| value(a).cmp(value(b)));
    order.dedup_by(|a, b| value(a) == value(b));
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
    /// The rows of the distinct values, in ascending byte order.
    entries: &'v [u32],
    values: &'v [u8],
}

impl<'v> Analysis<'v> {
    fn new(values: &'v [u8], width: usize, scratch: &'v mut Scratch) -> Analysis<'v> {
        assert!(width > 0 && values.len().is_multiple_of(width));
        let frame = (width <= INTEGER_WIDTH_MAX).then(|| frame(values, width, &mut scratch.ints));
        entries(values, width, &mut scratch.order);
        Analysis {
            rows: values.len() / width,
            width,
            frame,
            entries: &scratch.order,
            values,
        }
    }

    /// Distinct value `i`, in ascending byte order.
    fn entry(&self, i: usize) -> &'v [u8] {
        &self.values[self.entries[i] as usize * self.width..][..self.width]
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
                (0..self.entries.len()).for_each(|i| out.extend_from_slice(self.entry(i)));
                let index = |v: &[u8]| {
                    let found = self
                        .entries
                        .binary_search_by(|&e| self.values[e as usize * w..][..w].cmp(v));
                    found.expect("an entry") as u64
                };
                pack(out, values.chunks(w).map(index), bits);
            }
        }
        assert_eq!(out.len() - start, size);
    }
}

/// Appends `values`, of `width` bytes each, encoded with the codec the rule
/// picks, and returns it.
pub fn encode(values: &[u8], width: usize, out: &mut Vec<u8>) -> Codec {
    encode_with(values, width, &mut Scratch::default(), out)
}

/// [`encode`], with the buffers of `scratch`.
pub fn encode_with(values: &[u8], width: usize, scratch: &mut Scratch, out: &mut Vec<u8>) -> Codec {
    let a = Analysis::new(values, width, scratch);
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
    let mut scratch = Scratch::default();
    let a = Analysis::new(values, width, &mut scratch);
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

    /// Counts `n` bytes read before this column chunk to reach it.
    pub(crate) fn count(&self, n: usize) {
        self.touched.set(self.touched.get() + n);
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

/// What a column holds (document 03 section 2): values of a fixed width,
/// or String or Bytes values of at most a maximum length; any of them may
/// be Nullable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Type {
    pub kind: Kind,
    pub nullable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Each value its storage representation of this many bytes, at least 1
    /// (document 03 section 2.2).
    Fixed(u16),
    /// Bytes(max): at most `max` bytes.
    Bytes(u32),
    /// String(max): UTF-8 of at most `max` bytes.
    String(u32),
}

impl Type {
    /// A column of values of `width` bytes, never null.
    pub const fn fixed(width: u16) -> Type {
        Type {
            kind: Kind::Fixed(width),
            nullable: false,
        }
    }

    /// Bytes of the column in a row (document 03 section 2.4): its value,
    /// or a slot of two `u32` for a String or Bytes value, after a flag
    /// byte if it is nullable.
    pub fn width(self) -> usize {
        usize::from(self.nullable)
            + match self.kind {
                Kind::Fixed(w) => usize::from(w),
                Kind::Bytes(_) | Kind::String(_) => 8,
            }
    }

    /// The most bytes a value takes in a row, its contents included.
    pub fn bound(self) -> u64 {
        self.width() as u64 + u64::from(self.max().unwrap_or(0))
    }

    /// The longest String or Bytes value, `None` for a fixed width.
    pub fn max(self) -> Option<u32> {
        match self.kind {
            Kind::Fixed(_) => None,
            Kind::Bytes(max) | Kind::String(max) => Some(max),
        }
    }

    /// Codec ids in its column chunk: the validity's, then the values' or
    /// the offsets'.
    pub fn ids(self) -> usize {
        1 + usize::from(self.nullable)
    }

    /// The fewest bytes of its column chunk for one row or more: an id and
    /// one value (plain, a reference or an entry), or 4 bytes of offset,
    /// after an id and a flag if it is nullable.
    pub fn least(self) -> usize {
        2 * usize::from(self.nullable) + 1 + self.value_width()
    }

    /// Bytes of a value in its values chunk: its own, or an offset.
    fn value_width(self) -> usize {
        match self.kind {
            Kind::Fixed(w) => usize::from(w),
            Kind::Bytes(_) | Kind::String(_) => 4,
        }
    }
}

/// Appends the column chunk of `values` of type `ty`, one per row: `None`
/// for a null, else the value, a fixed-width value's storage representation
/// without a flag byte, or a String or Bytes value's contents. Each chunk in
/// it takes the codec the rule picks, so the same values always give the
/// same bytes. Refuses, before it appends anything, a String or Bytes value
/// longer than its maximum and a String value that is not UTF-8.
pub fn encode_values(ty: Type, values: &[Option<&[u8]>], out: &mut Vec<u8>) -> Result<(), Refused> {
    encode_values_with(ty, values.iter().copied(), &mut Scratch::default(), out)
}

/// [`encode_values`], with the values one per row from `values`, which it
/// goes through several times, and the buffers of `scratch`.
pub fn encode_values_with<'v>(
    ty: Type,
    values: impl Iterator<Item = Option<&'v [u8]>> + Clone,
    scratch: &mut Scratch,
    out: &mut Vec<u8>,
) -> Result<(), Refused> {
    if let Some(max) = ty.max() {
        for v in values.clone().flatten() {
            if v.len() as u64 > u64::from(max) {
                return Err(Refused::TooLong);
            }
            if matches!(ty.kind, Kind::String(_)) && std::str::from_utf8(v).is_err() {
                return Err(Refused::NotUtf8);
            }
        }
    }
    assert!(
        ty.nullable || values.clone().all(|v| v.is_some()),
        "a null in a column that is not nullable"
    );
    // Out of the scratch while it encodes them.
    let (mut flags, mut data) = (
        std::mem::take(&mut scratch.flags),
        std::mem::take(&mut scratch.data),
    );
    if ty.nullable {
        flags.clear();
        flags.extend(values.clone().map(|v| u8::from(v.is_some())));
        encode_with(&flags, 1, scratch, out);
    }
    data.clear();
    match ty.kind {
        Kind::Fixed(w) => {
            let w = usize::from(w);
            for v in values {
                match v {
                    Some(v) => {
                        assert_eq!(v.len(), w, "a value of the column's width");
                        data.extend_from_slice(v);
                    }
                    // A null's value is zero, so equal values give equal bytes.
                    None => data.resize(data.len() + w, 0),
                }
            }
            encode_with(&data, w, scratch, out);
        }
        Kind::Bytes(_) | Kind::String(_) => {
            let mut end = 0u32;
            for v in values.clone() {
                let len = u32::try_from(v.map_or(0, <[u8]>::len)).ok();
                end = len
                    .and_then(|len| end.checked_add(len))
                    .expect("contents of less than 4 GiB");
                data.extend_from_slice(&end.to_le_bytes());
            }
            encode_with(&data, 4, scratch, out);
            values.flatten().for_each(|v| out.extend_from_slice(v));
        }
    }
    (scratch.flags, scratch.data) = (flags, data);
    Ok(())
}

/// A column chunk of any [`Type`], its parameters checked, ready to read
/// the value at any row. It counts the bytes of the chunk it reads.
pub struct Values<'a> {
    ty: Type,
    rows: usize,
    /// The validity chunk of a nullable column.
    flags: Option<Column<'a>>,
    /// The values, or the end offset of each String or Bytes value.
    column: Column<'a>,
    /// The String or Bytes values' contents.
    contents: &'a [u8],
}

/// The `u32` at row `i` of a chunk of offsets.
fn offset(column: &Column, i: usize) -> Result<usize, Error> {
    let mut b = [0; 4];
    column.get(i, &mut b)?;
    Ok(u32::from_le_bytes(b) as usize)
}

impl<'a> Values<'a> {
    /// Reads the parameters of a column chunk of `rows` values of `ty` at
    /// the start of `bytes`, and returns it and its length. The length of a
    /// String or Bytes chunk takes its last offset, so that one is read too;
    /// nothing else of the data is, nor any byte after the chunk.
    pub fn parse(bytes: &'a [u8], rows: usize, ty: Type) -> Result<(Values<'a>, usize), Error> {
        let mut at = 0;
        let flags = if ty.nullable {
            let (flags, len) = Column::parse(bytes, rows, 1)?;
            at = len;
            Some(flags)
        } else {
            None
        };
        let (column, len) = Column::parse(&bytes[at..], rows, ty.value_width())?;
        at += len;
        let mut contents = &bytes[at..at];
        if ty.max().is_some() && rows > 0 {
            let end = offset(&column, rows - 1)?;
            contents = bytes[at..]
                .get(..end)
                .ok_or(Error::Corrupt("offsets inside the chunk's contents"))?;
            at += end;
        }
        let values = Values {
            ty,
            rows,
            flags,
            column,
            contents,
        };
        Ok((values, at))
    }

    /// Bytes of the chunk read so far: the parameters, the last offset of a
    /// String or Bytes chunk, and what each read of a value took.
    pub fn touched(&self) -> usize {
        self.flags.as_ref().map_or(0, Column::touched) + self.column.touched()
    }

    /// Counts `n` bytes read before this column chunk to reach it.
    pub(crate) fn count(&self, n: usize) {
        self.column.count(n);
    }

    /// Whether the value at row `i` is present: a nullable column's flag,
    /// which must be 0 or 1.
    fn present(&self, i: usize) -> Result<bool, Error> {
        let Some(flags) = &self.flags else {
            return Ok(true);
        };
        let mut flag = [0];
        flags.get(i, &mut flag)?;
        match flag[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(Error::Corrupt("a validity flag is 0 or 1")),
        }
    }

    /// The contents of the String or Bytes value at row `i`, `None` for a
    /// null. It reads the value's flag, its offset and the one before it,
    /// and its contents, never the values before it.
    pub fn contents(&self, i: usize) -> Result<Option<&'a [u8]>, Error> {
        let max = self.ty.max().expect("a String or Bytes column");
        assert!(i < self.rows);
        let present = self.present(i)?;
        let start = if i == 0 {
            0
        } else {
            offset(&self.column, i - 1)?
        };
        let end = offset(&self.column, i)?;
        if start > end || end > self.contents.len() {
            return Err(Error::Corrupt("offsets ascend inside the contents"));
        }
        let value = &self.contents[start..end];
        if value.len() as u64 > u64::from(max) || (!present && !value.is_empty()) {
            return Err(Error::Corrupt(
                "a value within its maximum, empty for a null",
            ));
        }
        self.column.count(value.len());
        if matches!(self.ty.kind, Kind::String(_)) && std::str::from_utf8(value).is_err() {
            return Err(Error::Corrupt("a String value is UTF-8"));
        }
        Ok(present.then_some(value))
    }

    /// Appends the value at row `i` to `out` and returns true, or returns
    /// false for a null and appends nothing: a fixed-width value's storage
    /// representation, without a flag byte, or a String or Bytes value's
    /// contents.
    pub fn get(&self, i: usize, out: &mut Vec<u8>) -> Result<bool, Error> {
        assert!(i < self.rows);
        let Kind::Fixed(w) = self.ty.kind else {
            let value = self.contents(i)?;
            out.extend_from_slice(value.unwrap_or_default());
            return Ok(value.is_some());
        };
        let present = self.present(i)?;
        let start = out.len();
        out.resize(start + usize::from(w), 0);
        self.column.get(i, &mut out[start..])?;
        if !present {
            let zero = out[start..].iter().all(|&b| b == 0);
            out.truncate(start);
            if !zero {
                return Err(Error::Corrupt("a null's value is zero"));
            }
        }
        Ok(present)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
