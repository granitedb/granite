//! Round trips of nullable and variable-length column chunks (T1.3.3):
//! `encode_values` and `Values` on String and Bytes chunks, nullable or
//! not, and on chunks of every fixed-width type, nullable or not.
//!
//! Input: a column type (`values_common.rs`), then the values, each a
//! control byte and its bytes: a null if the column is nullable and bit 7 is
//! set; else for a fixed width `width` bytes, for String and Bytes as many
//! as bits 0 to 6 say, which may be more than the maximum. At most 8,192
//! values, a chunk of a single-column group. The values must encode, unless
//! one is longer than the maximum or a String value is not UTF-8, which is
//! refused with nothing appended; what encodes is as long as it says, reads
//! back value by value touching a bounded number of bytes, and encodes to
//! the same bytes again.

#![no_main]

#[path = "values_common.rs"]
mod common;

use granite_columnar::codec::{Kind, Values, encode_values};
use granite_columnar::part::{CHUNK_ROWS_MAX, Refused};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((head, mut rest)) = data.split_first_chunk::<4>() else {
        return;
    };
    let ty = common::column_type(head);
    let mut values: Vec<Option<&[u8]>> = Vec::new();
    while let [control, tail @ ..] = rest {
        if values.len() == CHUNK_ROWS_MAX {
            break;
        }
        if ty.nullable && control & 0x80 != 0 {
            values.push(None);
            rest = tail;
            continue;
        }
        let len = match ty.kind {
            Kind::Fixed(w) => usize::from(w),
            _ => usize::from(control & 0x7f),
        };
        let Some((value, tail)) = tail.split_at_checked(len) else {
            break;
        };
        values.push(Some(value));
        rest = tail;
    }

    let refused = values.iter().flatten().find_map(|v| match ty.max() {
        Some(max) if v.len() as u64 > u64::from(max) => Some(Refused::TooLong),
        Some(_) if matches!(ty.kind, Kind::String(_)) && std::str::from_utf8(v).is_err() => {
            Some(Refused::NotUtf8)
        }
        _ => None,
    });
    let mut out = vec![0xab];
    let result = encode_values(ty, &values, &mut out);
    if let Some(refused) = refused {
        assert_eq!(result, Err(refused));
        assert_eq!(out, [0xab], "nothing appended");
        return;
    }
    result.expect("valid values encode");

    let (v, len) = Values::parse(&out[1..], values.len(), ty).expect("an encoding");
    assert_eq!(len, out.len() - 1);
    let mut value = Vec::new();
    for (i, expected) in values.iter().enumerate() {
        value.clear();
        let before = v.touched();
        let present = v.get(i, &mut value).expect("an encoded value");
        assert_eq!(present.then_some(&value[..]), *expected, "row {i}");
        assert!(v.touched() - before <= common::READ_MAX + value.len());
    }
    let mut again = vec![0xab];
    encode_values(ty, &values, &mut again).unwrap();
    assert_eq!(again, out);
});
