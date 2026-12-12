//! The primary-key filter of T1.3.4 (document 01 section 4, Primary-key
//! filter, version 1): a golden filter, no false negatives, the measured
//! false-positive rate at 10 bits per key, and the one-line access pattern
//! of a query through a part.
//!
//! The false-negative gate at its full size, 100,000,000 keys, and the
//! measured rates: `GRANITE_FULL=1 cargo test --release --locked -p
//! granite-columnar --test filter -- --nocapture`. The comparison of the
//! filter kinds for the report (`bench/results/t1-3-4-filter.md`):
//! `cargo test --release --locked -p granite-columnar --test filter compare
//! -- --ignored --nocapture`.

use std::time::Instant;

use granite_columnar::filter::{self, LINE, LINES_PER_BLOCK, Line};
use granite_columnar::part::{CONTENT_SIZE, Error, Header, Layout, Schema, write};
use granite_io::memory::SplitMix64;
use granite_storage::grid::{HEADER_SIZE, Reference};

fn full() -> bool {
    std::env::var_os("GRANITE_FULL").is_some()
}

/// Key `i` of 16 random bytes from `seed`.
fn random(seed: u64, i: u64) -> [u8; 16] {
    let mut rng = SplitMix64(seed ^ i.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let mut key = [0; 16];
    key[..8].copy_from_slice(&rng.next_u64().to_le_bytes());
    key[8..].copy_from_slice(&rng.next_u64().to_le_bytes());
    key
}

/// Time-ordered id `i`, 16 bytes big-endian: a millisecond timestamp in the
/// high 64 bits, a sequence in the low, 1,000 ids a millisecond. An odd
/// `odd` gives the id between id `i` and the next of the same millisecond,
/// which no even id is.
fn sequential(i: u64, odd: u64) -> [u8; 16] {
    let id = u128::from(1_765_000_000_000 + i / 1_000) << 64 | u128::from(i % 1_000 * 2 + odd);
    id.to_be_bytes()
}

/// The filter of `n` keys, and the share of `probes` absent keys it passes.
fn rate(n: u64, probes: u64, key: impl Fn(u64, u64) -> [u8; 16]) -> f64 {
    let lines = filter::lines(n);
    let f = filter::build((0..n).map(|i| filter::hash(&key(i, 0))), lines);
    let passed = (0..probes)
        .filter(|&i| {
            let h = filter::hash(&key(i, 1));
            filter::contains(&f[filter::line(h, lines) as usize], h)
        })
        .count();
    passed as f64 / probes as f64
}

/// The bytes of the filter of 2,560 keys (50 lines, 10 bits a key) are
/// those committed, on every platform CI runs: one line per filter line,
/// in hex.
#[test]
fn golden_filter() {
    let keys = (0..2_560u32).map(|i| {
        if i.is_multiple_of(2) {
            format!("key{i}").into_bytes()
        } else {
            u64::from(i).to_be_bytes().to_vec()
        }
    });
    let lines = filter::build(keys.map(|k| filter::hash(&k)), filter::lines(2_560));
    assert_eq!(lines.len(), 50);
    let actual: String = lines
        .iter()
        .map(|l| l.iter().map(|b| format!("{b:02x}")).collect::<String>() + "\n")
        .collect();
    if actual != include_str!("golden/filter.hex") {
        if std::env::var_os("GRANITE_BLESS").is_some() {
            let path = format!("{}/tests/golden/filter.hex", env!("CARGO_MANIFEST_DIR"));
            std::fs::write(path, &actual).unwrap();
        }
        panic!("the filter differs from tests/golden/filter.hex; GRANITE_BLESS=1 rewrites it");
    }
}

/// Every inserted key passes: 100,000,000 keys with `GRANITE_FULL=1`,
/// 1,000,000 otherwise; half random, half time-ordered ids.
#[test]
fn no_false_negatives() {
    let n: u64 = if full() { 100_000_000 } else { 1_000_000 };
    let key = |i: u64| {
        if i.is_multiple_of(2) {
            random(1, i)
        } else {
            sequential(i, 0)
        }
    };
    let lines = filter::lines(n);
    let start = Instant::now();
    let f = filter::build((0..n).map(|i| filter::hash(&key(i))), lines);
    let built = start.elapsed();
    let missed = (0..n)
        .filter(|&i| {
            let h = filter::hash(&key(i));
            !filter::contains(&f[filter::line(h, lines) as usize], h)
        })
        .count();
    println!(
        "{n} keys, {lines} lines ({:.3} bits a key), built in {built:?}, queried in {:?}: {missed} false negatives",
        (lines * LINE as u64 * 8) as f64 / n as f64,
        start.elapsed() - built,
    );
    assert_eq!(missed, 0);
}

/// At exactly 10 bits a key (a multiple of 256 keys), the share of absent
/// keys that pass is at most 1.0%, for random keys and for time-ordered
/// ids, the absent ids between the present ones.
#[test]
fn false_positive_rate_at_10_bits_a_key() {
    let (n, probes) = if full() {
        (9_999_872, 10_000_000)
    } else {
        (1_000_192, 1_000_000)
    };
    assert_eq!(filter::lines(n) * LINE as u64 * 8, 10 * n);
    let random = rate(n, probes, |i, absent| random(2 + absent, i));
    let sequential = rate(n, probes, sequential);
    println!(
        "{n} keys, {probes} absent probes: random {:.4}%, time-ordered {:.4}%",
        100.0 * random,
        100.0 * sequential
    );
    assert!(random <= 0.01 && sequential <= 0.01);
}

/// A part's filter, read through its header: a query reads one 64-byte
/// line of one filter block, at a 64-byte boundary of the block, and the
/// rest of the block does not change its answer. Every key of the part
/// passes, and a part whose filter misses one of its keys is refused.
#[test]
fn a_query_reads_one_cache_line_of_a_part() {
    // 300,000 rows: 5,860 lines, three filter blocks.
    let keys: Vec<[u8; 8]> = (0..300_000u64).map(|i| (i * 3).to_be_bytes()).collect();
    let values: Vec<[u8; 8]> = (0..300_000u64).map(u64::to_le_bytes).collect();
    let rows: Vec<(&[u8], &[u8])> = keys
        .iter()
        .zip(&values)
        .map(|(k, v)| (&k[..], &v[..]))
        .collect();
    let mut part = write(&Schema::new(0, &[], Layout::Row), 0, &rows).unwrap();
    let h = part.header.clone();
    assert_eq!(h.filter_blocks, 3);
    let first = (h.data_blocks + h.key_index_blocks + h.ordinal_index_blocks) as usize;
    assert_eq!(part.blocks.len(), first + 3);

    // Every filter block with every byte flipped.
    let mut flipped: Vec<Vec<u8>> = part.blocks[first..]
        .iter()
        .map(|b| b.iter().map(|x| !x).collect())
        .collect();
    let mut passed = 0;
    for i in 0..600_000u64 {
        let hash = filter::hash(&i.to_be_bytes());
        let (block, at) = h.filter(hash);
        assert!((first..first + 3).contains(&block));
        assert!((HEADER_SIZE + at).is_multiple_of(LINE) && at + LINE <= CONTENT_SIZE);
        let line: &Line = part.blocks[block][at..at + LINE].try_into().unwrap();
        let answer = filter::contains(line, hash);
        // Every byte of the block but the line's flipped: the same answer.
        let other = &mut flipped[block - first];
        other[at..at + LINE].copy_from_slice(line);
        assert_eq!(
            filter::contains(other[at..at + LINE].try_into().unwrap(), hash),
            answer
        );
        other[at..at + LINE].iter_mut().for_each(|x| *x = !*x);
        if i.is_multiple_of(3) {
            assert!(answer, "key {i} is in the part");
        } else {
            passed += u64::from(answer);
        }
    }
    assert!(
        passed < 400_000 / 100,
        "{passed} of 400,000 absent keys pass"
    );

    // Clearing the line of the part's first key makes the full read refuse it.
    let (block, at) = h.filter(filter::hash(&keys[0]));
    part.blocks[block][at..at + LINE].fill(0);
    let blocks: Vec<&[u8]> = part.blocks.iter().map(|b| &b[..]).collect();
    assert_eq!(
        h.rows(&blocks, &[]),
        Err(Error::Corrupt("the filter holds every key"))
    );
}

/// The writer's filter blocks depend on the keys alone: parts of the same
/// keys with other values, schemas, layouts and levels have the same filter
/// bytes, which are those of `filter::build` laid out in blocks.
#[test]
fn the_same_keys_give_the_same_filter_from_the_writer() {
    let keys: Vec<[u8; 8]> = (0..5_000u64).map(|i| (i * 7).to_be_bytes()).collect();
    let filter_of = |schema: Schema, level: u8, width: usize, seed: u8| {
        let values: Vec<Vec<u8>> = (0..keys.len())
            .map(|i| (0..width).map(|j| (i * 31 + j) as u8 ^ seed).collect())
            .collect();
        let rows: Vec<(&[u8], &[u8])> = keys
            .iter()
            .zip(&values)
            .map(|(k, v)| (&k[..], &v[..]))
            .collect();
        let part = write(&schema, level, &rows).unwrap();
        let h = &part.header;
        let first = (h.data_blocks + h.key_index_blocks + h.ordinal_index_blocks) as usize;
        part.blocks[first..].concat()
    };
    let a = filter_of(Schema::new(0, &[], Layout::Row), 0, 8, 0);
    let wide = [granite_columnar::codec::Type::fixed(4); 3];
    let b = filter_of(Schema::new(9, &wide, Layout::Columnar), 5, 20, 0x5a);
    assert_eq!(a, b);
    let lines = filter::build(keys.iter().map(|k| filter::hash(k)), filter::lines(5_000));
    let mut block = [&[0; 32][..], lines.as_flattened()].concat();
    block.resize(CONTENT_SIZE, 0);
    assert_eq!(a, block);
}

/// A header whose filter block count is not the one its rows need is
/// refused.
#[test]
fn a_wrong_filter_block_count_is_refused() {
    let rows: Vec<([u8; 4], [u8; 8])> = (0..10u32).map(|i| (i.to_be_bytes(), [0; 8])).collect();
    let rows: Vec<(&[u8], &[u8])> = rows.iter().map(|(k, v)| (&k[..], &v[..])).collect();
    let mut part = write(&Schema::new(0, &[], Layout::Row), 0, &rows).unwrap();
    let reference = Reference {
        address: 1,
        checksum: 0,
    };
    part.header.blocks = vec![reference; part.blocks.len()];
    let mut header = part.header.encode();
    assert!(Header::decode(&header).is_ok());
    header[60..64].copy_from_slice(&2u32.to_le_bytes());
    assert_eq!(
        Header::decode(&header),
        Err(Error::Corrupt("block and chunk counts"))
    );
    assert_eq!(LINES_PER_BLOCK, 2_047);
}

// The comparison of the report: the filter of the format against a
// split-block bloom filter and a standard ribbon filter, built here only
// for the comparison.

/// A split-block bloom filter (Parquet's, widened): blocks of `words`
/// 64-bit words or 32-bit words, one bit set in each word.
struct Split {
    blocks: Vec<u64>,
    count: u64,
    /// Log2 of a word's bits.
    shift: u32,
}

const SALT: [u32; 8] = [
    0x47b6_137b,
    0x4497_4d91,
    0x8824_ad5b,
    0xa2b7_289d,
    0x7054_95c7,
    0x2df1_424b,
    0x9efc_4947,
    0x5c6b_fb31,
];

impl Split {
    /// `block` bits a block, in 8 words: 256 is Parquet's.
    fn new(n: u64, block: u64) -> Split {
        let count = (n * 10).div_ceil(block);
        Split {
            blocks: vec![0; (count * block / 64) as usize],
            count,
            shift: (block / 8).trailing_zeros(),
        }
    }
    fn bits(count: u64, shift: u32, h: u128) -> impl Iterator<Item = usize> {
        let block = (((h >> 64) * u128::from(count)) >> 64) as usize;
        let start = block << (shift + 3);
        SALT.iter().enumerate().map(move |(w, s)| {
            start + (w << shift) + ((h as u32).wrapping_mul(*s) >> (32 - shift)) as usize
        })
    }
    fn insert(&mut self, h: u128) {
        for b in Split::bits(self.count, self.shift, h) {
            self.blocks[b / 64] |= 1 << (b % 64);
        }
    }
    fn contains(&self, h: u128) -> bool {
        Split::bits(self.count, self.shift, h).all(|b| self.blocks[b / 64] & 1 << (b % 64) != 0)
    }
}

/// A standard ribbon filter (Dillinger and Walzer, 2021) of 128-bit
/// coefficient rows and `r` result bits, its solution interleaved in
/// blocks of 128 slots as RocksDB stores it: a query reads `r` 16-byte
/// words of each of the two blocks its 128 slots meet.
struct Ribbon {
    starts: u64,
    r: usize,
    seed: u64,
    solution: Vec<u128>,
}

impl Ribbon {
    fn row(&self, h: u128) -> (usize, u128, u16) {
        let lo = (h as u64) ^ self.seed;
        let start = (((h >> 64) * u128::from(self.starts)) >> 64) as usize;
        let mut rng = SplitMix64(lo);
        let coefficients = u128::from(rng.next_u64()) << 64 | u128::from(rng.next_u64()) | 1;
        let result = (rng.next_u64() as u16) & ((1 << self.r) - 1);
        (start, coefficients, result)
    }

    /// The filter of `hashes` with `overhead` extra slots a key, or `None`
    /// when the keys do not band after 8 seeds.
    fn new(hashes: &[u128], r: usize, overhead: f64) -> Option<Ribbon> {
        let slots = ((hashes.len() as f64 * (1.0 + overhead)) as usize).div_ceil(128) * 128 + 128;
        'seed: for seed in 0..8u64 {
            let mut f = Ribbon {
                starts: (slots - 127) as u64,
                r,
                seed: seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                solution: Vec::new(),
            };
            let (mut c, mut rs) = (vec![0u128; slots], vec![0u16; slots]);
            for &h in hashes {
                let (mut i, mut cr, mut rr) = f.row(h);
                loop {
                    if c[i] == 0 {
                        (c[i], rs[i]) = (cr, rr);
                        break;
                    }
                    cr ^= c[i];
                    rr ^= rs[i];
                    if cr == 0 {
                        if rr == 0 {
                            break;
                        }
                        continue 'seed;
                    }
                    let tz = cr.trailing_zeros();
                    i += tz as usize;
                    cr >>= tz;
                }
            }
            // Back substitution, one state per result bit: bit k of a state
            // is the solution of slot i + k.
            let mut state = vec![0u128; r];
            f.solution = vec![0; slots / 128 * r];
            for i in (0..slots).rev() {
                for (b, s) in state.iter_mut().enumerate() {
                    *s <<= 1;
                    let bit = (c[i] & *s).count_ones() as u16 & 1 ^ (rs[i] >> b & 1);
                    *s |= u128::from(bit);
                    f.solution[i / 128 * r + b] |= u128::from(bit) << (i % 128);
                }
            }
            return Some(f);
        }
        None
    }

    fn contains(&self, h: u128) -> bool {
        let (start, c, result) = self.row(h);
        let (block, offset) = (start / 128, start % 128);
        (0..self.r).all(|b| {
            let low = self.solution[block * self.r + b] >> offset;
            let window = if offset == 0 {
                low
            } else {
                low | self.solution[(block + 1) * self.r + b] << (128 - offset)
            };
            (c & window).count_ones() as u16 & 1 == result >> b & 1
        })
    }

    fn bits(&self) -> u64 {
        self.solution.len() as u64 * 128
    }
}

#[test]
#[ignore = "a measurement for the report, in the release profile"]
fn compare() {
    let n: u64 = 9_999_872; // a multiple of 256 keys: exactly 10 bits a key
    let probes = 10_000_000;
    for (name, key) in [
        (
            "random",
            &(|i: u64, a: u64| random(5 + a, i)) as &dyn Fn(u64, u64) -> [u8; 16],
        ),
        ("time-ordered", &sequential),
    ] {
        let present: Vec<u128> = (0..n).map(|i| filter::hash(&key(i, 0))).collect();
        let absent: Vec<u128> = (0..probes).map(|i| filter::hash(&key(i, 1))).collect();
        println!("\n{name} keys: {n} present, {probes} absent; hashing not timed");
        println!(
            "| Filter | Bits a key | False positives | Build ns a key | Query ns a key (absent) | Bytes a query reads |"
        );
        println!("|---|---:|---:|---:|---:|---:|");
        let report =
            |filter: &str, bits: u64, build: f64, query: f64, passed: usize, bytes: &str| {
                println!(
                    "| {filter} | {:.3} | {:.4}% | {:.1} | {:.1} | {bytes} |",
                    bits as f64 / n as f64,
                    100.0 * passed as f64 / probes as f64,
                    build * 1e9 / n as f64,
                    query * 1e9 / probes as f64,
                );
            };

        let t = Instant::now();
        let lines = filter::lines(n);
        let f = filter::build(present.iter().copied(), lines);
        let build = t.elapsed().as_secs_f64();
        let t = Instant::now();
        let passed = absent
            .iter()
            .filter(|&&h| filter::contains(&f[filter::line(h, lines) as usize], h))
            .count();
        let query = t.elapsed().as_secs_f64();
        assert!(
            present
                .iter()
                .all(|&h| filter::contains(&f[filter::line(h, lines) as usize], h))
        );
        report(
            "blocked bloom, 512-bit lines, 6 bits (the format's)",
            lines * LINE as u64 * 8,
            build,
            query,
            passed,
            "64",
        );

        // Blocks of a line's bits and of half that, Parquet's.
        for block in [LINE as u64 * 8, LINE as u64 * 4] {
            let t = Instant::now();
            let mut s = Split::new(n, block);
            present.iter().for_each(|&h| s.insert(h));
            let build = t.elapsed().as_secs_f64();
            let t = Instant::now();
            let passed = absent.iter().filter(|&&h| s.contains(h)).count();
            let query = t.elapsed().as_secs_f64();
            assert!(present.iter().all(|&h| s.contains(h)));
            let name = format!("split-block bloom, {block}-bit blocks, 8 words");
            report(
                &name,
                s.blocks.len() as u64 * 64,
                build,
                query,
                passed,
                &(block / 8).to_string(),
            );
        }

        for r in [7, 9] {
            // The fewest extra slots, of these, with which the keys band.
            let t = Instant::now();
            let (f, overhead) = [0.03, 0.05, 0.08, 0.12]
                .into_iter()
                .find_map(|o| Some((Ribbon::new(&present, r, o)?, o)))
                .expect("the keys band");
            let build = t.elapsed().as_secs_f64();
            let t = Instant::now();
            let passed = absent.iter().filter(|&&h| f.contains(h)).count();
            let query = t.elapsed().as_secs_f64();
            assert!(present.iter().all(|&h| f.contains(h)));
            let name = format!(
                "standard ribbon, w = 128, r = {r}, {:.0}% slots over keys",
                overhead * 100.0
            );
            report(
                &name,
                f.bits(),
                build,
                query,
                passed,
                &format!("{} to {}", 16 * r, 32 * r),
            );
        }
    }
}
