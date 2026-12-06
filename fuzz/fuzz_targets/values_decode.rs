//! The decoder of nullable and variable-length column chunks (T1.3.3) on
//! arbitrary bytes: `Values::parse` and `Values::get` never panic, and
//! refuse with a typed `Error::Corrupt`. Offsets that are not monotonic,
//! that point outside the contents, or that wrap around are never read as
//! a value: the target reads every offset on its own through
//! `Column::get` and checks each value it is given against them.
//!
//! Input: a column type (`values_common.rs`), rows (`u16`, little-endian,
//! modulo 8,193), then the chunk's bytes. Whatever is read is within the
//! column's maximum, UTF-8 for a String, empty for a null, and touches a
//! bounded number of bytes; when every value reads, they encode again and
//! read back the same.

#![no_main]

#[path = "values_common.rs"]
mod common;

use granite_columnar::codec::{Column, Kind, Values, encode_values};
use granite_columnar::part::Error;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((head, rest)) = data.split_first_chunk::<4>() else {
        return;
    };
    let ty = common::column_type(head);
    let [r0, r1, ref bytes @ ..] = *rest else {
        return;
    };
    let rows = usize::from(u16::from_le_bytes([r0, r1])) % 8_193;
    let v = match Values::parse(bytes, rows, ty) {
        Ok((v, len)) => {
            assert!(len <= bytes.len());
            v
        }
        Err(e) => {
            assert!(matches!(e, Error::Corrupt(_)), "{e:?}");
            return;
        }
    };

    // Each String or Bytes value's end, read on its own: the offsets chunk
    // follows the validity chunk.
    let ends: Vec<Option<usize>> = match ty.max() {
        None => Vec::new(),
        Some(_) => {
            let at = match ty.nullable {
                true => Column::parse(bytes, rows, 1).expect("parsed").1,
                false => 0,
            };
            let (offsets, _) = Column::parse(&bytes[at..], rows, 4).expect("parsed");
            (0..rows)
                .map(|i| {
                    let mut b = [0; 4];
                    offsets.get(i, &mut b).ok()?;
                    Some(u32::from_le_bytes(b) as usize)
                })
                .collect()
        }
    };
    let total = ends.last().map(|e| e.expect("parse read the last offset"));

    let (mut decoded, mut value) = (Vec::new(), Vec::new());
    for i in 0..rows {
        value.clear();
        let before = v.touched();
        match v.get(i, &mut value) {
            Ok(present) => {
                assert!(v.touched() - before <= common::READ_MAX + value.len());
                match ty.kind {
                    Kind::Fixed(w) => {
                        assert_eq!(value.len(), if present { usize::from(w) } else { 0 })
                    }
                    Kind::Bytes(max) | Kind::String(max) => {
                        let start = if i == 0 { Some(0) } else { ends[i - 1] };
                        let (start, end) = (start.expect("read"), ends[i].expect("read"));
                        // The gate: a value read lies between ascending
                        // offsets inside the contents.
                        assert!(start <= end && Some(end) <= total);
                        assert_eq!(value.len(), end - start);
                        assert!(value.len() as u64 <= u64::from(max));
                        assert!(present || value.is_empty());
                        if matches!(ty.kind, Kind::String(_)) {
                            assert!(std::str::from_utf8(&value).is_ok());
                        }
                    }
                }
                decoded.push(present.then(|| value.clone()));
            }
            Err(e) => assert!(matches!(e, Error::Corrupt(_)), "{e:?}"),
        }
    }
    if decoded.len() == rows {
        let values: Vec<Option<&[u8]>> = decoded.iter().map(|v| v.as_deref()).collect();
        let mut out = Vec::new();
        encode_values(ty, &values, &mut out).expect("values that read encode");
        let (again, len) = Values::parse(&out, rows, ty).expect("an encoding");
        assert_eq!(len, out.len());
        for (i, expected) in values.iter().enumerate() {
            value.clear();
            let present = again.get(i, &mut value).expect("an encoded value");
            assert_eq!(present.then_some(&value[..]), *expected);
        }
    }
});
