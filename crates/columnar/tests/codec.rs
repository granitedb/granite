//! The lightweight codecs of T1.3.2: round trips for every codec and every
//! fixed-width type, reads at one row against the full decode, the bytes a
//! read touches, refused corruptions, and golden encodings.

use granite_columnar::codec::{CODECS, Codec, Column, encode, encode_as};
use granite_columnar::part::{CHUNK_ROWS_MAX, Error};
use granite_io::memory::SplitMix64;

/// Bytes `x` as a little-endian integer, negated.
fn negate(x: &[u8]) -> Vec<u8> {
    let mut carry = 1u16;
    x.iter()
        .map(|&b| {
            let s = u16::from(!b) + carry;
            carry = s >> 8;
            s as u8
        })
        .collect()
}

/// 10^p - 1 in `w` bytes, little-endian.
fn nines(p: u8, w: usize) -> Vec<u8> {
    let mut x = vec![0u8; w];
    x[0] = 1;
    for _ in 0..p {
        let mut carry = 0u16;
        for b in &mut x {
            let s = u16::from(*b) * 10 + carry;
            (*b, carry) = (s as u8, s >> 8);
        }
    }
    // x - 1 = !(-x)
    negate(&x).iter().map(|&b| !b).collect()
}

/// Every fixed-width type of document 03 section 2.2, by name, with its
/// smallest and largest value as stored, which give its width. The codecs
/// read bytes, so a type matters to them by its width and its values; the
/// random values below are any bytes of the width, which hold every value
/// of the type and more.
fn types() -> Vec<(String, [Vec<u8>; 2])> {
    let unsigned = |w| [vec![0; w], vec![0xff; w]];
    let signed = |w| {
        let mut min = vec![0; w];
        min[w - 1] = 0x80;
        let max = min.iter().map(|b| !b).collect();
        [min, max]
    };
    let float = |min: &[u8], max: &[u8]| [min.to_vec(), max.to_vec()];
    let mut t: Vec<(String, [Vec<u8>; 2])> = [
        ("u8", unsigned(1)),
        ("u16", unsigned(2)),
        ("u32", unsigned(4)),
        ("u64", unsigned(8)),
        ("u128", unsigned(16)),
        ("u256", unsigned(32)),
        ("i8", signed(1)),
        ("i16", signed(2)),
        ("i32", signed(4)),
        ("i64", signed(8)),
        ("i128", signed(16)),
        ("i256", signed(32)),
        (
            "f32",
            float(&f32::MIN.to_le_bytes(), &f32::MAX.to_le_bytes()),
        ),
        (
            "f64",
            float(&f64::MIN.to_le_bytes(), &f64::MAX.to_le_bytes()),
        ),
        ("bool", [vec![0], vec![1]]),
        ("date", signed(4)),
        ("timestamp", signed(8)),
        ("duration", signed(8)),
        ("uuid", unsigned(16)),
        ("id128", unsigned(16)),
        ("fixed_bytes(1)", unsigned(1)),
        ("fixed_bytes(3)", unsigned(3)),
        ("fixed_bytes(40)", unsigned(40)),
        ("enum8, max 5", [vec![0], vec![5]]),
        (
            "enum16, max 300",
            [vec![0; 2], 300u16.to_le_bytes().to_vec()],
        ),
        ("low_cardinality(u16)", unsigned(2)),
    ]
    .into_iter()
    .map(|(n, e)| (n.to_string(), e))
    .collect();
    for (p, w) in [
        (1, 4),
        (9, 4),
        (10, 8),
        (18, 8),
        (19, 16),
        (38, 16),
        (39, 32),
        (76, 32),
    ] {
        let max = nines(p, w);
        t.push((format!("decimal({p})"), [negate(&max), max]));
    }
    // A null is the flag 0 and zeros; the largest is the flag 1 and the
    // inner type's largest.
    for inner in ["u8", "i32", "u64", "i64", "u128", "f64", "bool"] {
        let max = &t.iter().find(|(n, _)| n == inner).unwrap().1[1];
        let nullable = [vec![0; 1 + max.len()], [&[1][..], max].concat()];
        t.push((format!("nullable({inner})"), nullable));
    }
    t
}

/// Random bytes of `w`.
fn random(rng: &mut SplitMix64, w: usize) -> Vec<u8> {
    (0..w).map(|_| rng.next_u64() as u8).collect()
}

/// `x` plus `d`, as little-endian integers of `x.len()` bytes.
fn add(x: &[u8], d: u64) -> Vec<u8> {
    let mut carry = u128::from(d);
    x.iter()
        .map(|&b| {
            let s = u128::from(b) + (carry & 0xff);
            carry = (carry >> 8) + (s >> 8);
            s as u8
        })
        .collect()
}

/// `rows` values between or at `min` and `max`, from one of several shapes:
/// random, close to a base (frame of reference), from a few distinct values
/// (dictionary), all equal, or the extremes.
fn column(rng: &mut SplitMix64, [min, max]: &[Vec<u8>; 2], rows: usize) -> Vec<u8> {
    let w = min.len();
    let base = random(rng, w);
    let bits = rng.next_u64() % 66;
    let pool: Vec<Vec<u8>> = (0..1 + rng.next_u64() % 20)
        .map(|_| random(rng, w))
        .collect();
    let shape = rng.next_u64() % 6;
    (0..rows)
        .flat_map(|_| match shape {
            0 => random(rng, w),
            1 => add(
                &base,
                rng.next_u64() & (u64::MAX >> (64 - bits.clamp(1, 64))),
            ),
            2 => pool[(rng.next_u64() % pool.len() as u64) as usize].clone(),
            3 => base.clone(),
            4 => [min, max][(rng.next_u64() % 2) as usize].clone(),
            _ => [min, max, &base][(rng.next_u64() % 3) as usize].clone(),
        })
        .collect()
}

/// Checks that `encoded` decodes to `values`, all at once and one row at a
/// time, and that it is exactly as long as it says.
fn check(encoded: &[u8], values: &[u8], w: usize) {
    let rows = values.len() / w;
    let (col, len) = Column::parse(encoded, rows, w).unwrap();
    assert_eq!(len, encoded.len());
    let mut all = Vec::new();
    col.decode(&mut all).unwrap();
    assert_eq!(all, values);
    let mut one = vec![0; w];
    for i in 0..rows {
        col.get(i, &mut one).unwrap();
        assert_eq!(one, values[i * w..][..w], "row {i}");
    }
}

/// Encodes `values` with every codec that applies and with the rule's
/// choice, checks each, and checks that the choice is the shortest. Returns
/// the codecs that applied.
fn round_trip(values: &[u8], w: usize) -> Vec<Codec> {
    let mut applied = Vec::new();
    let mut shortest = usize::MAX;
    for codec in CODECS {
        let mut out = Vec::new();
        if encode_as(codec, values, w, &mut out) {
            assert_eq!(out[0], codec as u8);
            check(&out, values, w);
            shortest = shortest.min(out.len());
            applied.push(codec);
        }
    }
    let mut out = Vec::new();
    let codec = encode(values, w, &mut out);
    check(&out, values, w);
    assert_eq!(out.len(), shortest);
    let mut again = Vec::new();
    assert_eq!(encode(values, w, &mut again), codec);
    assert_eq!(again, out);
    applied
}

/// Round trips and reads at one row, for every codec and fixed-width type:
/// empty, one row, all equal, the extremes, and 100 random chunks of up to
/// 8,192 rows per type. `GRANITE_SEED` picks the seed.
#[test]
fn every_codec_round_trips_every_fixed_width_type() {
    let seed = std::env::var("GRANITE_SEED").map_or(1, |s| s.parse().unwrap());
    println!("seed {seed}");
    let mut rng = SplitMix64(seed);
    let mut seen = [0usize; 4];
    for (name, extremes) in types() {
        let [min, max] = &extremes;
        let w = min.len();
        println!("{name}: {w} bytes");
        let fixed = [
            Vec::new(),
            min.clone(),
            max.repeat(100),
            min.repeat(CHUNK_ROWS_MAX),
            [min.clone(), max.clone()].concat().repeat(7),
        ];
        for values in &fixed {
            round_trip(values, w);
        }
        // Every codec applies to an empty chunk, codecs 1 and 2 up to 16 bytes.
        assert_eq!(round_trip(&[], w).len(), if w <= 16 { 4 } else { 2 });
        for _ in 0..100 {
            let rows = match rng.next_u64() % 8 {
                0 => CHUNK_ROWS_MAX,
                1 => (rng.next_u64() % 8) as usize,
                _ => (rng.next_u64() % 2_000) as usize,
            };
            let values = column(&mut rng, &extremes, rows);
            let mut out = Vec::new();
            seen[encode(&values, w, &mut out) as usize] += 1;
            round_trip(&values, w);
        }
    }
    // The random chunks reach every codec through the choice rule.
    assert!(seen.iter().all(|&n| n > 0), "{seen:?}");
}

/// A read at one row touches the parameters and that row's bytes, the
/// same bound for a chunk of 1 row as for one of 100,000.
#[test]
fn a_read_touches_bytes_independent_of_the_chunk_length() {
    let mut rng = SplitMix64(2);
    for w in [1, 4, 8, 9, 16, 32] {
        // The parameters (at most 5 or 2 + w bytes), then at most w bytes of
        // a plain value, 9 of a packed field, or 5 + w of a dictionary read.
        let bound = (2 + w) + (9 + w);
        for codec in CODECS {
            for rows in [1, 100, CHUNK_ROWS_MAX, 100_000] {
                let values: Vec<u8> = (0..rows * w)
                    .map(|i| {
                        if i % w == 0 {
                            rng.next_u64() as u8 & 0x7f
                        } else {
                            0
                        }
                    })
                    .collect();
                let mut out = Vec::new();
                if !encode_as(codec, &values, w, &mut out) {
                    continue;
                }
                let mut value = vec![0; w];
                let mut max = 0;
                for _ in 0..100 {
                    let (col, _) = Column::parse(&out, rows, w).unwrap();
                    let i = (rng.next_u64() % rows as u64) as usize;
                    col.get(i, &mut value).unwrap();
                    assert_eq!(value, values[i * w..][..w]);
                    max = max.max(col.touched());
                }
                println!(
                    "{codec:?} width {w} rows {rows}: at most {max} of {} bytes",
                    out.len()
                );
                assert!(max <= bound, "{codec:?} {w} {rows}: {max}");
            }
        }
    }
}

#[test]
fn corrupt_column_chunks_are_refused() {
    let corrupt = |bytes: &[u8], rows: usize, w: usize| match Column::parse(bytes, rows, w) {
        Err(Error::Corrupt(rule)) => rule,
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("accepted {bytes:?}"),
    };
    assert_eq!(corrupt(&[], 0, 1), "a column chunk inside its bytes");
    assert_eq!(corrupt(&[4], 0, 1), "a known codec");
    assert_eq!(corrupt(&[0, 1, 2], 3, 1), "a column chunk inside its bytes");
    assert_eq!(
        corrupt(&[1, 9, 0], 0, 1),
        "an integer codec's width and bits"
    );
    assert_eq!(
        corrupt(&[2, 65, 0], 0, 1),
        "an integer codec's width and bits"
    );
    let wide = [&[2, 0][..], &[0; 17]].concat();
    assert_eq!(corrupt(&wide, 0, 17), "an integer codec's width and bits");
    assert_eq!(
        corrupt(&[3, 3, 0, 0, 0, 1, 2, 3], 2, 1),
        "dictionary entries, 1 to the rows"
    );
    assert_eq!(
        corrupt(&[3, 0, 0, 0, 0], 1, 1),
        "dictionary entries, 1 to the rows"
    );
    assert_eq!(
        corrupt(&[3, 1, 0, 0, 0], 0, 1),
        "dictionary entries, 1 to the rows"
    );
    assert_eq!(
        corrupt(&[0], usize::MAX, 2),
        "a column chunk inside its bytes"
    );

    // Three entries take indexes of 2 bits; index 3 names none.
    let (col, _) = Column::parse(&[3, 3, 0, 0, 0, 7, 8, 9, 0b1110_0100], 4, 1).unwrap();
    let mut v = [0];
    col.get(2, &mut v).unwrap();
    assert_eq!(v, [9]);
    let refused = Err(Error::Corrupt("a dictionary index names an entry"));
    assert_eq!(col.get(3, &mut v), refused);
    assert_eq!(col.decode(&mut Vec::new()), refused);
}

// Golden encodings: the rule's codec and bytes for fixed columns, compared
// with the committed text, one column a line: its name, its codec id and
// its encoding in hex.

fn golden_columns() -> Vec<(&'static str, usize, Vec<u8>)> {
    let mut rng = SplitMix64(3);
    let le = |v: Vec<u64>, w: usize| -> Vec<u8> {
        v.iter()
            .flat_map(|x| x.to_le_bytes()[..w].to_vec())
            .collect()
    };
    let mut r = |n: u64| -> Vec<u64> { (0..64).map(|_| rng.next_u64() % n).collect() };
    let ids: Vec<u8> = (0..16u128)
        .flat_map(|i| ((0x0193_0000_0000u128 + i * 3) << 80 | i).to_le_bytes())
        .collect();
    vec![
        ("empty u64", 8, Vec::new()),
        ("one u32", 4, 7u32.to_le_bytes().to_vec()),
        ("equal u64", 8, le(vec![1_234_567; 64], 8)),
        ("random u64", 8, le(r(u64::MAX), 8)),
        ("u8 below 6", 1, le(r(6), 1)),
        ("u16 below 1000", 2, le(r(1_000), 2)),
        (
            "i32 -3 to 3",
            4,
            le(
                r(7).iter().map(|x| (*x as i32 - 3) as u32 as u64).collect(),
                4,
            ),
        ),
        (
            "ts from 1.7e18 within 10^6",
            8,
            le(
                r(1_000_000)
                    .iter()
                    .map(|x| 1_700_000_000_000_000_000 + x)
                    .collect(),
                8,
            ),
        ),
        (
            "ts from 1.7e18 within 60,000",
            8,
            le(
                r(60_000)
                    .iter()
                    .map(|x| 1_700_000_000_000_000_000 + x)
                    .collect(),
                8,
            ),
        ),
        (
            "u64 of 3 values",
            8,
            le(r(3).iter().map(|x| x * 0x1111_2222_3333).collect(), 8),
        ),
        ("bool", 1, le(r(2), 1)),
        ("id128 time-ordered", 16, ids),
        (
            "fixed bytes 20 of 2",
            20,
            (0..32).flat_map(|i| [i as u8 % 2; 20]).collect(),
        ),
        (
            "fixed bytes 20 random",
            20,
            (0..8).flat_map(|i| [i as u8 * 31 + 1; 20]).collect(),
        ),
        (
            "nullable u32",
            5,
            (0..32u32)
                .flat_map(|i| {
                    if i % 3 == 0 {
                        vec![0; 5]
                    } else {
                        [&[1u8][..], &(i * 100).to_le_bytes()].concat()
                    }
                })
                .collect(),
        ),
    ]
}

#[test]
fn golden_encodings() {
    let mut actual = String::new();
    for (name, w, values) in golden_columns() {
        let mut out = Vec::new();
        let codec = encode(&values, w, &mut out);
        check(&out, &values, w);
        let hex: String = out.iter().map(|x| format!("{x:02x}")).collect();
        actual += &format!("{name}: {} {hex}\n", codec as u8);
    }
    let text = include_str!("golden/codecs.txt");
    if actual != text {
        if std::env::var_os("GRANITE_BLESS").is_some() {
            let path = format!("{}/tests/golden/codecs.txt", env!("CARGO_MANIFEST_DIR"));
            std::fs::write(path, &actual).unwrap();
        }
        panic!("the encodings differ from tests/golden/codecs.txt; GRANITE_BLESS=1 rewrites it");
    }
    // Every codec is in the golden file.
    for codec in CODECS {
        assert!(
            text.lines()
                .any(|l| l.contains(&format!(": {} ", codec as u8)))
        );
    }
}

// Throughput and compression on three reference data sets, for the report
// bench/results/t1-3-2-codecs.md. Run with
// `cargo test --release -p granite-columnar --test codec -- --ignored --nocapture`.

/// 1,000 chunks of 8,192 values of each reference data set, from seed 4:
/// commit timestamps, transfer amounts and currency codes.
fn reference_sets() -> Vec<(&'static str, usize, Vec<Vec<u8>>)> {
    let mut rng = SplitMix64(4);
    let (chunks, rows) = (1_000, CHUNK_ROWS_MAX);
    // Nanosecond commit timestamps, as `_ts`: ascending, a batch of about
    // 200 rows sharing one timestamp, batches 0 to 1 ms apart.
    let mut ts = 1_700_000_000_000_000_000u64;
    let mut timestamps = Vec::new();
    for _ in 0..chunks {
        let mut c = Vec::with_capacity(rows * 8);
        for _ in 0..rows {
            if rng.next_u64().is_multiple_of(200) {
                ts += rng.next_u64() % 1_000_000;
            }
            c.extend_from_slice(&ts.to_le_bytes());
        }
        timestamps.push(c);
    }
    // Signed i64 amounts in cents: magnitudes log-uniform from 1 to 10^7,
    // debits and credits equally likely.
    let amounts = (0..chunks)
        .map(|_| {
            (0..rows)
                .flat_map(|_| {
                    let digits = rng.next_u64() % 8;
                    let m = (rng.next_u64() % 10u64.pow(digits as u32 + 1)) as i64;
                    let v = if rng.next_u64().is_multiple_of(2) {
                        m
                    } else {
                        -m
                    };
                    v.to_le_bytes()
                })
                .collect()
        })
        .collect();
    // Currency codes as FixedBytes(8): 40 codes, the first few far more
    // frequent (the index is the smallest of three uniform draws).
    let codes: Vec<[u8; 8]> = (0..40u8)
        .map(|i| [b'C', b'U', b'R', b'A' + i % 26, b'A' + i / 26, 0, 0, 0])
        .collect();
    let currencies = (0..chunks)
        .map(|_| {
            (0..rows)
                .flat_map(|_| {
                    let i = (0..3).map(|_| rng.next_u64() % 40).min().unwrap();
                    codes[i as usize]
                })
                .collect()
        })
        .collect();
    vec![
        ("timestamps u64", 8, timestamps),
        ("amounts i64", 8, amounts),
        ("currencies fixed bytes 8", 8, currencies),
    ]
}

#[test]
#[ignore = "a measurement for bench/results, run in release"]
fn throughput() {
    use std::time::Instant;
    for (name, w, chunks) in reference_sets() {
        let plain: usize = chunks.iter().map(Vec::len).sum();
        for codec in [None].into_iter().chain(CODECS.map(Some)) {
            let start = Instant::now();
            let mut encoded = Vec::new();
            let mut chosen = [0usize; 4];
            for c in &chunks {
                let mut out = Vec::new();
                match codec {
                    None => chosen[encode(c, w, &mut out) as usize] += 1,
                    Some(codec) => assert!(encode_as(codec, c, w, &mut out)),
                }
                encoded.push(out);
            }
            let encode_time = start.elapsed();
            let size: usize = encoded.iter().map(Vec::len).sum();
            let start = Instant::now();
            let mut all = Vec::with_capacity(CHUNK_ROWS_MAX * w);
            for (e, c) in encoded.iter().zip(&chunks) {
                all.clear();
                let (col, _) = Column::parse(e, c.len() / w, w).unwrap();
                col.decode(&mut all).unwrap();
                assert_eq!(&all, c);
            }
            let decode_time = start.elapsed();
            let mut rng = SplitMix64(5);
            let (gets, mut value) = (1_000_000, vec![0; w]);
            let start = Instant::now();
            for _ in 0..gets {
                let k = (rng.next_u64() % encoded.len() as u64) as usize;
                let (col, _) = Column::parse(&encoded[k], CHUNK_ROWS_MAX, w).unwrap();
                col.get(
                    (rng.next_u64() % CHUNK_ROWS_MAX as u64) as usize,
                    &mut value,
                )
                .unwrap();
            }
            let get_time = start.elapsed();
            let mbs = |t: std::time::Duration| plain as f64 / t.as_secs_f64() / 1e6;
            println!(
                "{name} | {} | {:.2} | {:.0} | {:.0} | {:.1} | {chosen:?}",
                codec.map_or("rule".into(), |c| format!("{c:?}")),
                plain as f64 / size as f64,
                mbs(encode_time),
                mbs(decode_time),
                get_time.as_nanos() as f64 / gets as f64,
            );
        }
    }
}

/// The reference and bits of frame of reference at the edges: a type's
/// minimum and maximum together, values that wrap around 2^(8 width), equal
/// values, and 16-byte values, down to the widths it no longer takes.
#[test]
fn the_frame_reference_at_the_edges() {
    let le = |w: usize, v: &[u128]| -> Vec<u8> {
        v.iter()
            .flat_map(|x| x.to_le_bytes()[..w].to_vec())
            .collect()
    };
    let (i64_min, i128_min) = (1u128 << 63, 1u128 << 127);
    // Width, values, and the reference and bits, if the codec applies.
    type Case = (usize, Vec<u128>, Option<(u128, u8)>);
    let cases: Vec<Case> = vec![
        // i8 and i64 minimum and maximum: neighbours on the circle.
        (1, vec![0x80, 0x7f], Some((0x7f, 1))),
        (8, vec![i64_min, i64_min - 1], Some((i64_min - 1, 1))),
        // u8 and u128 minimum and maximum.
        (1, vec![0, 0xff], Some((0xff, 1))),
        (16, vec![0, u128::MAX], Some((u128::MAX, 1))),
        (16, vec![i128_min, i128_min - 1], Some((i128_min - 1, 1))),
        // Through 2^(8 width): -2 to 1 as i16, -3 and 3 as i32.
        (2, vec![0xfffe, 0xffff, 0, 1], Some((0xfffe, 2))),
        (4, vec![3, 0xffff_fffd], Some((0xffff_fffd, 3))),
        // Equal values.
        (4, vec![7; 5], Some((7, 0))),
        (16, vec![u128::MAX; 3], Some((u128::MAX, 0))),
        // 64 bits apart, the most; 65 and 128 bits do not apply.
        (16, vec![5, 5 + (1 << 64) - 1], Some((5, 64))),
        (16, vec![5, 5 + (1 << 64)], None),
        (16, vec![0, i128_min], None),
        // Equal gaps: the one that wraps around counts first.
        (3, vec![0, 0x55_5555, 0xaa_aaaa], Some((0, 24))),
        (1, vec![0x10, 0x90], Some((0x10, 8))),
    ];
    for (w, v, expected) in cases {
        let values = le(w, &v);
        let mut out = Vec::new();
        let applies = encode_as(Codec::FrameOfReference, &values, w, &mut out);
        assert_eq!(applies, expected.is_some(), "{v:x?}");
        if let Some((reference, bits)) = expected {
            assert_eq!(out[1], bits, "{v:x?}");
            assert_eq!(out[2..2 + w], reference.to_le_bytes()[..w], "{v:x?}");
            check(&out, &values, w);
        }
        round_trip(&values, w);
    }
}
