//! The body of the codec targets (T1.3.2), one target per decoder:
//! `codec_plain`, `codec_fixed_width`, `codec_frame_of_reference` and
//! `codec_dictionary`. Each decoder must never panic on arbitrary bytes,
//! read the same value at a row as the full decode, touch a bounded number
//! of bytes per row read, and round-trip any values.
//!
//! Input: rows (`u16`, little-endian, modulo 8,193, the most of a chunk of a
//! single-column group), a width (`u8`, 1 + it modulo 40, so wider than the
//! integer codecs take too), then the bytes. The target's codec id is put in
//! front of the bytes and the result read as a column chunk of those rows
//! and width. The same bytes, cut to whole values, are then encoded with
//! the target's codec and with the codec the rule picks, and read back.

use granite_columnar::codec::{Codec, Column, encode, encode_as};

fn read(column: &Column, rows: usize, width: usize) -> Option<Vec<u8>> {
    let mut all = Vec::new();
    column.decode(&mut all).ok()?;
    assert_eq!(all.len(), rows * width);
    let mut value = vec![0; width];
    // Every row of a short chunk, a spread of a long one.
    for i in (0..rows).step_by(1 + rows / 500) {
        let before = column.touched();
        column.get(i, &mut value).expect("a row the full decode read");
        assert_eq!(value, all[i * width..][..width]);
        // A packed field takes at most 9 bytes, then a dictionary entry
        // `width`; a plain value `width`.
        assert!(column.touched() - before <= 9 + width);
    }
    Some(all)
}

pub fn run(codec: Codec, data: &[u8]) {
    let [r0, r1, w, ref rest @ ..] = *data else {
        return;
    };
    let rows = usize::from(u16::from_le_bytes([r0, r1])) % 8_193;
    let width = 1 + usize::from(w) % 40;

    let bytes = [&[codec as u8][..], rest].concat();
    if let Ok((column, len)) = Column::parse(&bytes, rows, width) {
        assert!(len <= bytes.len() && column.codec() == codec);
        let _ = read(&column, rows, width);
    }

    let values = &rest[..rest.len() / width * width];
    let rows = values.len() / width;
    let mut out = Vec::new();
    if encode_as(codec, values, width, &mut out) {
        let (column, len) = Column::parse(&out, rows, width).expect("an encoding");
        assert_eq!(len, out.len());
        assert_eq!(read(&column, rows, width).expect("an encoding"), values);
    }
    let mut out = Vec::new();
    let chosen = encode(values, width, &mut out);
    let (column, _) = Column::parse(&out, rows, width).expect("an encoding");
    assert_eq!(column.codec(), chosen);
    assert_eq!(read(&column, rows, width).expect("an encoding"), values);
}
