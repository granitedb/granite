//! The column type of the T1.3.3 targets `values_round_trip` and
//! `values_decode`, from the first four input bytes: a kind byte (modulo 3:
//! a fixed width, Bytes or String; bit 2 Nullable), a width (1 + a `u8`
//! modulo 40, which holds the width of every fixed-width type up to 32
//! bytes, decimals and FixedBytes(N) of up to 40 included), and a maximum
//! length (`u16`, little-endian).

use granite_columnar::codec::{Kind, Type};

pub fn column_type(data: &[u8; 4]) -> Type {
    let width = 1 + u16::from(data[1]) % 40;
    let max = u32::from(u16::from_le_bytes([data[2], data[3]]));
    let kind = match data[0] % 3 {
        0 => Kind::Fixed(width),
        1 => Kind::Bytes(max),
        _ => Kind::String(max),
    };
    Type {
        kind,
        nullable: data[0] & 4 != 0,
    }
}

/// The most bytes one read of a value touches besides the value itself: a
/// flag (a packed field of at most 9 bytes and a dictionary entry of 1), and
/// two offsets (9 and 4 each), or a fixed value's field and entry.
pub const READ_MAX: usize = 10 + 2 * 13 + 40;
