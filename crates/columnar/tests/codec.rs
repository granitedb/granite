//! The lightweight codecs of T1.3.2: round trips for every codec and every
//! fixed-width type, reads at one row against the full decode, the bytes a
//! read touches, refused corruptions, and golden encodings.

use granite_columnar::codec::{CODECS, Codec, Column, encode, encode_as};
use granite_columnar::part::Error;
use granite_io::memory::SplitMix64;
use granite_types::storage::decode_fixed;
use granite_types::{TimePrecision, Type};

/// Every fixed-width type of document 03 section 2.2, by kind and width.
fn types() -> Vec<Type> {
    use Type::*;
    let mut t = vec![
        U8,
        U16,
        U32,
        U64,
        U128,
        Type::U256,
        I8,
        I16,
        I32,
        I64,
        I128,
        Type::I256,
        F32,
        F64,
        Bool,
        Date,
        Timestamp(TimePrecision::Nanos),
        Duration(TimePrecision::Micros),
        Uuid,
        Id128,
        FixedBytes(1),
        FixedBytes(3),
        FixedBytes(40),
        Enum8 { max: 5 },
        Enum16 { max: 300 },
    ];
    for precision in [1, 9, 10, 18, 19, 38, 39, 76] {
        t.push(Decimal {
            precision,
            scale: 0,
        });
    }
    for inner in [U8, I32, U64, I64, U128, F64, Bool] {
        t.push(Nullable(Box::new(inner)));
    }
    t.push(LowCardinality(Box::new(U16)));
    t
}

fn width(ty: &Type) -> usize {
    ty.fixed_width().unwrap() as usize
}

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

/// The smallest and largest value of `ty`, stored.
fn extremes(ty: &Type) -> [Vec<u8>; 2] {
    let w = width(ty);
    let signed = |w| {
        let mut min = vec![0; w];
        min[w - 1] = 0x80;
        let max = min.iter().map(|b| !b).collect();
        [min, max]
    };
    match ty {
        Type::I8
        | Type::I16
        | Type::I32
        | Type::I64
        | Type::I128
        | Type::I256
        | Type::Date
        | Type::Timestamp(_)
        | Type::Duration(_) => signed(w),
        Type::F32 => [f32::MIN, f32::MAX].map(|x| x.to_le_bytes().to_vec()),
        Type::F64 => [f64::MIN, f64::MAX].map(|x| x.to_le_bytes().to_vec()),
        Type::Bool => [vec![0], vec![1]],
        Type::Enum8 { max } => [vec![0], vec![*max]],
        Type::Enum16 { max } => [vec![0; 2], max.to_le_bytes().to_vec()],
        Type::Decimal { precision, .. } => {
            let max = nines(*precision, w);
            [negate(&max), max]
        }
        Type::Nullable(inner) => [vec![0; w], [&[1], &extremes(inner)[1][..]].concat()],
        Type::LowCardinality(inner) => extremes(inner),
        _ => [vec![0; w], vec![0xff; w]],
    }
}

/// `x`, if it is a valid value of `ty`, or zero, which always is.
fn valid(ty: &Type, x: Vec<u8>) -> Vec<u8> {
    if decode_fixed(ty, &x).is_ok() {
        x
    } else {
        vec![0; x.len()]
    }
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

/// `rows` valid values of `ty`, from one of several shapes: random, close
/// to a base (frame of reference), from a few distinct values (dictionary),
/// all equal, or the extremes.
fn column(rng: &mut SplitMix64, ty: &Type, rows: usize) -> Vec<u8> {
    let w = width(ty);
    let [min, max] = extremes(ty);
    let base = valid(ty, random(rng, w));
    let bits = rng.next_u64() % 66;
    let pool: Vec<Vec<u8>> = (0..1 + rng.next_u64() % 20)
        .map(|_| valid(ty, random(rng, w)))
        .collect();
    let shape = rng.next_u64() % 6;
    (0..rows)
        .flat_map(|_| match shape {
            0 => valid(ty, random(rng, w)),
            1 => valid(
                ty,
                add(
                    &base,
                    rng.next_u64() & (u64::MAX >> (64 - bits.clamp(1, 64))),
                ),
            ),
            2 => pool[(rng.next_u64() % pool.len() as u64) as usize].clone(),
            3 => base.clone(),
            4 => [&min, &max][(rng.next_u64() % 2) as usize].clone(),
            _ => [&min, &max, &base][(rng.next_u64() % 3) as usize].clone(),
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
    for ty in types() {
        let w = width(&ty);
        let [min, max] = extremes(&ty);
        assert!(decode_fixed(&ty, &min).is_ok() && decode_fixed(&ty, &max).is_ok());
        let fixed = [
            Vec::new(),
            min.clone(),
            max.repeat(100),
            min.repeat(8_192),
            [min.clone(), max.clone()].concat().repeat(7),
        ];
        for values in &fixed {
            round_trip(values, w);
        }
        // Every codec applies to an empty chunk and to one of equal values.
        assert_eq!(round_trip(&[], w).len(), if w <= 16 { 4 } else { 2 });
        for _ in 0..100 {
            let rows = match rng.next_u64() % 8 {
                0 => 8_192,
                1 => (rng.next_u64() % 8) as usize,
                _ => (rng.next_u64() % 2_000) as usize,
            };
            let values = column(&mut rng, &ty, rows);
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
            for rows in [1, 100, 8_192, 100_000] {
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
            "ts from 1.7e18 in 2^20",
            8,
            le(
                r(1 << 20)
                    .iter()
                    .map(|x| 1_700_000_000_000_000_000 + x)
                    .collect(),
                8,
            ),
        ),
        (
            "ts from 1.7e18 in 2^16",
            8,
            le(
                r(1 << 16)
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
    let (chunks, rows) = (1_000, 8_192);
    // Nanosecond commit timestamps, as `_ts`: ascending, a batch of a few
    // hundred rows sharing one timestamp, batches 0 to 1 ms apart.
    let mut ts = 1_700_000_000_000_000_000u64;
    let mut timestamps = Vec::new();
    for _ in 0..chunks {
        let mut c = Vec::with_capacity(rows * 8);
        for _ in 0..rows {
            if rng.next_u64() % 256 == 0 {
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
                    let v = if rng.next_u64() % 2 == 0 { m } else { -m };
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
            let mut all = Vec::with_capacity(8_192 * w);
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
                let (col, _) = Column::parse(&encoded[k], 8_192, w).unwrap();
                col.get((rng.next_u64() % 8_192) as usize, &mut value)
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
