//! The part format of T1.3.1 (document 01 section 4): golden parts, round
//! trips over random schemas, chunk bounds and independence, determinism,
//! schema evolution and the version check.

use granite_base::checksum::checksum;
use granite_columnar::part::{
    BLOCKS_MAX, CHUNK_ROWS_MAX, CONTENT_SIZE, ENTRIES, Entry, Error, Header, Layout, Part, Rows,
    Schema, TARGET, TooLarge, WIDTH_MAX, write,
};
use granite_io::memory::SplitMix64;
use granite_storage::grid::Reference;

/// Fills the header's references as a grid would, the blocks written at
/// addresses from 1, and returns the header block's content.
fn seal(part: &mut Part) -> Vec<u8> {
    part.header.blocks = part
        .blocks
        .iter()
        .enumerate()
        .map(|(i, b)| Reference {
            address: i as u64 + 1,
            checksum: checksum(b),
        })
        .collect();
    part.header.encode()
}

fn read(header: &[u8], blocks: &[Vec<u8>], added: &[u8]) -> Result<Rows, Error> {
    let blocks: Vec<&[u8]> = blocks.iter().map(|b| &b[..]).collect();
    Header::decode(header)?.rows(&blocks, added)
}

fn borrow(rows: &Rows) -> Vec<(&[u8], &[u8])> {
    rows.iter().map(|(k, v)| (&k[..], &v[..])).collect()
}

/// Every entry of the ordinal index, in order.
fn entries(part: &Part) -> Vec<Entry> {
    let h = &part.header;
    (0..h.entries())
        .map(|k| h.entry(k, &part.blocks[h.place(k).0]).unwrap())
        .collect()
}

// Golden parts: one per layout, compared byte for byte with the committed
// text (each line a block's content in hex, trailing zeros left out: the
// header first, then blocks 0 on), and read back from it.

fn golden_rows() -> Rows {
    (0..5u64)
        .map(|i| {
            let mut v = (1_000 + i).to_le_bytes().to_vec(); // _ts
            v.extend_from_slice(&(i as u32 * 7).to_le_bytes());
            v.push(i as u8 % 2);
            v.extend_from_slice(&(u64::MAX - i).to_le_bytes());
            (format!("key{i}").into_bytes(), v)
        })
        .collect()
}

fn golden(layout: Layout, text: &str, file: &str) {
    let rows = golden_rows();
    let schema = Schema::new(3, &[4, 1, 8], layout);
    let mut part = write(&schema, 1, &borrow(&rows)).unwrap();
    let header = seal(&mut part);
    let hex = |b: &[u8]| {
        let end = b.iter().rposition(|&x| x != 0).map_or(0, |e| e + 1);
        b[..end]
            .iter()
            .map(|x| format!("{x:02x}"))
            .collect::<String>()
            + "\n"
    };
    let actual: String = std::iter::once(&header)
        .chain(&part.blocks)
        .map(|b| hex(b))
        .collect();
    if actual != text {
        if std::env::var_os("GRANITE_BLESS").is_some() {
            let path = format!("{}/tests/golden/{file}", env!("CARGO_MANIFEST_DIR"));
            std::fs::write(path, &actual).unwrap();
        }
        panic!("the part differs from tests/golden/{file}; GRANITE_BLESS=1 rewrites it");
    }
    let mut blocks: Vec<Vec<u8>> = text
        .lines()
        .map(|l| {
            let mut b: Vec<u8> = (0..l.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&l[i..i + 2], 16).unwrap())
                .collect();
            b.resize(CONTENT_SIZE, 0);
            b
        })
        .collect();
    let header = blocks.remove(0);
    assert_eq!(read(&header, &blocks, &[]).unwrap(), rows);
}

#[test]
fn golden_row() {
    golden(Layout::Row, include_str!("golden/row.hex"), "row.hex");
}

#[test]
fn golden_columnar() {
    golden(
        Layout::Columnar,
        include_str!("golden/columnar.hex"),
        "columnar.hex",
    );
}

#[test]
fn golden_groups() {
    let layout = Layout::Groups(vec![vec![2], vec![1, 0]]);
    golden(layout, include_str!("golden/groups.hex"), "groups.hex");
}

// Random parts.

fn random_layout(rng: &mut SplitMix64, kind: u64, columns: u16) -> Layout {
    match kind {
        0 => Layout::Row,
        1 => Layout::Columnar,
        _ => {
            let mut order: Vec<u16> = (0..columns).collect();
            for i in (1..order.len()).rev() {
                order.swap(i, rng.next_u64() as usize % (i + 1));
            }
            let mut groups = vec![Vec::new()];
            for c in order {
                if !groups.last().unwrap().is_empty() && rng.next_u64().is_multiple_of(4) {
                    groups.push(Vec::new());
                }
                groups.last_mut().unwrap().push(c);
            }
            Layout::Groups(groups)
        }
    }
}

/// A random schema of 1 to 100 columns and random rows for it.
fn random_part(rng: &mut SplitMix64, kind: u64) -> (Schema, Rows) {
    let columns = 1 + rng.next_u64() % 100;
    let widths: Vec<u16> = (0..columns)
        .map(|_| match rng.next_u64() % 10 {
            0 => 1 + rng.next_u64() % 600,
            n => 1 << (n % 6),
        } as u16)
        .collect();
    let layout = random_layout(rng, kind, columns as u16);
    let schema = Schema::new(rng.next_u64(), &widths, layout);
    let count = match rng.next_u64() % 20 {
        0 => CHUNK_ROWS_MAX as u64 + rng.next_u64() % 10_000,
        _ => 1 + rng.next_u64() % 300,
    };
    // Keep a case to about a megabyte.
    let count = count.min(1_000_000 / schema.width() as u64).max(1);
    let long = rng.next_u64().is_multiple_of(4);
    // Each column random, one value, or values close together, so that
    // every codec is chosen.
    let shapes: Vec<(u64, u8)> = schema
        .widths
        .iter()
        .flat_map(|&w| {
            let (shape, base) = (rng.next_u64() % 3, rng.next_u64() as u8);
            std::iter::repeat_n((shape, base), usize::from(w))
        })
        .collect();
    let rows = (0..count as u32)
        .map(|i| {
            let mut key = i.to_be_bytes().to_vec();
            let extra = if long { 524 } else { 1 + rng.next_u64() % 40 };
            key.extend((0..rng.next_u64() % extra).map(|_| rng.next_u64() as u8));
            let values = shapes
                .iter()
                .map(|&(shape, base)| match shape {
                    0 => rng.next_u64() as u8,
                    1 => base,
                    _ => base ^ (rng.next_u64() % 4) as u8,
                })
                .collect();
            (key, values)
        })
        .collect();
    (schema, rows)
}

/// Round trips, chunk bounds and determinism over 1,000 random parts of
/// the layout `kind`; `GRANITE_SEED` picks the seed.
fn round_trips(kind: u64) {
    let seed = std::env::var("GRANITE_SEED").map_or(kind, |s| s.parse().unwrap());
    println!("seed {seed}");
    let mut rng = SplitMix64(seed);
    for case in 0..1_000 {
        let (schema, rows) = random_part(&mut rng, kind);
        let level = (case % 7) as u8;
        let mut part = write(&schema, level, &borrow(&rows)).unwrap();
        let header = seal(&mut part);
        assert_eq!(
            read(&header, &part.blocks, &[]).unwrap(),
            rows,
            "case {case}"
        );

        // The chunk bounds, and the chunking rule exactly.
        let h = &part.header;
        let entries = entries(&part);
        for e in &entries[..h.key_chunks as usize] {
            let next = rows.get((e.first + u64::from(e.rows)) as usize);
            assert!(e.rows == 1 || e.length as usize <= TARGET);
            assert!(next.is_none_or(|(key, _)| e.length as usize + 2 + key.len() > TARGET));
        }
        let mut k = h.key_chunks as usize;
        for (group, &chunks) in schema.groups.iter().zip(&h.chunks) {
            let w: usize = group
                .iter()
                .map(|&c| usize::from(schema.widths[usize::from(c)]))
                .sum();
            let per = if group.len() == 1 {
                CHUNK_ROWS_MAX.min((CONTENT_SIZE - 2) / w)
            } else {
                (TARGET / w).max(1)
            };
            for (i, e) in entries[k..k + chunks as usize].iter().enumerate() {
                if group.len() == 1 {
                    assert!(e.rows as usize <= CHUNK_ROWS_MAX);
                } else {
                    assert!(e.length as usize <= 2 * TARGET);
                }
                let last = i + 1 == chunks as usize;
                assert!(e.rows as usize == per || (last && e.rows as usize <= per));
            }
            k += chunks as usize;
        }

        // The same rows give the same bytes.
        let mut again = write(&schema, level, &borrow(&rows)).unwrap();
        assert_eq!((seal(&mut again), again.blocks), (header, part.blocks));
    }
}

#[test]
fn round_trip_row() {
    round_trips(0);
}

#[test]
fn round_trip_columnar() {
    round_trips(1);
}

#[test]
fn round_trip_groups() {
    round_trips(2);
}

#[test]
fn every_chunk_decodes_alone() {
    let mut rng = SplitMix64(7);
    for case in 0..30 {
        let (schema, rows) = random_part(&mut rng, case % 3);
        let mut part = write(&schema, 0, &borrow(&rows)).unwrap();
        seal(&mut part);
        let entries = entries(&part);
        let h = &part.header;
        let offsets: Vec<usize> = schema
            .widths
            .iter()
            .scan(0, |at, &w| {
                *at += usize::from(w);
                Some(*at - usize::from(w))
            })
            .collect();
        // Which group each entry after the key chunks belongs to.
        let groups: Vec<usize> = h
            .chunks
            .iter()
            .enumerate()
            .flat_map(|(g, &n)| std::iter::repeat_n(g, n as usize))
            .collect();
        for (k, e) in entries.iter().enumerate() {
            let mut block = part.blocks[e.block as usize].clone();
            for other in entries.iter().filter(|o| o.block == e.block && *o != e) {
                let at = other.offset as usize;
                block[at..at + other.length as usize].fill(0);
            }
            let chunk = h.chunk(e, &block).unwrap();
            let run = &rows[e.first as usize..][..e.rows as usize];
            if k < h.key_chunks as usize {
                let keys: Vec<u8> = run
                    .iter()
                    .flat_map(|(key, _)| [&(key.len() as u16).to_le_bytes()[..], key].concat())
                    .collect();
                assert_eq!(chunk, keys);
                continue;
            }
            let g = groups[k - h.key_chunks as usize];
            for &c in &schema.groups[g] {
                let (at, w) = (
                    offsets[usize::from(c)],
                    usize::from(schema.widths[usize::from(c)]),
                );
                let expected: Vec<u8> = run
                    .iter()
                    .flat_map(|(_, v)| &v[at..at + w])
                    .copied()
                    .collect();
                let mut values = Vec::new();
                h.column(g, c, e.rows, chunk)
                    .unwrap()
                    .decode(&mut values)
                    .unwrap();
                assert_eq!(values, expected);
            }
        }
    }
}

/// A part of format version 3 built by hand, field by field as document 01
/// section 4 gives them: schema version 1, a table of one `u32` column,
/// `row` layout, two rows. Read after the table gained a `u16` column with
/// default 42, its rows get the default.
#[test]
fn a_hand_built_older_part_reads_after_a_column_is_added() {
    let le = |v: u64, n: usize| v.to_le_bytes()[..n].to_vec();
    let keys = b"ab".to_vec();
    let key_chunk = [le(1, 2), b"a".to_vec(), le(1, 2), b"b".to_vec()].concat();
    // The chunk header's version, then each column: `_ts` (10, 20) and the
    // u32 (7, 8) both frame of reference, of 4 and 1 bits a value.
    let group_chunk = [
        vec![1],
        vec![2, 4],
        le(10, 8),
        vec![0xa0],
        vec![2, 1],
        le(7, 4),
        vec![0b10],
    ]
    .concat();
    let mut data = [&key_chunk[..], &group_chunk].concat();
    let key_index = [le(1, 4), le(1, 2), b"a".to_vec()].concat();
    let entry = |offset: u64, chunk: &[u8]| {
        [
            le(0, 8),
            le(2, 4),
            le(0, 4),
            le(offset, 4),
            le(chunk.len() as u64, 4),
        ]
        .concat()
        .into_iter()
        .chain(checksum(chunk).to_le_bytes())
        .collect::<Vec<u8>>()
    };
    let mut ordinal = [entry(0, &key_chunk), entry(6, &group_chunk)].concat();
    let mut key_index = key_index;
    for b in [&mut data, &mut key_index, &mut ordinal] {
        b.resize(CONTENT_SIZE, 0);
    }
    let blocks = vec![data, key_index, ordinal];
    let mut header = [
        le(3, 2),   // format version
        vec![0, 0], // level, zero
        le(2, 2),   // columns
        le(1, 2),   // groups
        le(1, 8),   // schema version
        le(2, 8),   // rows
        le(10, 8),  // ts min
        le(20, 8),  // ts max
        le(1, 4),   // data blocks
        le(1, 4),   // key index blocks
        le(1, 4),   // ordinal index blocks
        le(1, 4),   // key chunks
        le(1, 2),   // key min length
        le(1, 2),   // key max length
        vec![0; 4], // zero
        keys,       // key min, key max
        le(8, 2),   // _ts: width, bytes
        le(11, 8),
        le(4, 2), // the u32 column
        le(7, 8),
        le(2, 2), // the group: columns, chunks, columns
        le(1, 4),
        le(0, 2),
        le(1, 2),
    ]
    .concat();
    for (i, b) in blocks.iter().enumerate() {
        header.extend(le(i as u64 + 1, 8));
        header.extend(checksum(b).to_le_bytes());
    }
    header.resize(CONTENT_SIZE, 0);

    // The writer makes the same bytes from the same rows.
    let old = Schema::new(1, &[4], Layout::Row);
    let rows = vec![
        (b"a".to_vec(), [le(10, 8), le(7, 4)].concat()),
        (b"b".to_vec(), [le(20, 8), le(8, 4)].concat()),
    ];
    let mut part = write(&old, 0, &borrow(&rows)).unwrap();
    assert_eq!((seal(&mut part), &part.blocks), (header.clone(), &blocks));

    let now = Schema::new(2, &[4, 2], Layout::Row);
    let decoded = Header::decode(&header).unwrap();
    assert_eq!(decoded.schema.version, 1);
    assert_eq!(decoded.schema.widths[..], now.widths[..2]);
    let added = 42u16.to_le_bytes();
    let expected: Rows = rows
        .into_iter()
        .map(|(k, v)| (k, [&v[..], &added].concat()))
        .collect();
    assert_eq!(read(&header, &blocks, &added).unwrap(), expected);
}

#[test]
fn an_unknown_version_is_refused() {
    let rows = golden_rows();
    let mut part = write(&Schema::new(3, &[4, 1, 8], Layout::Row), 0, &borrow(&rows)).unwrap();
    let mut header = seal(&mut part);
    // Version 2 parts have address-bound blocks; they are refused too.
    for version in [0u16, 1, 2, 4, u16::MAX] {
        header[..2].copy_from_slice(&version.to_le_bytes());
        assert_eq!(Header::decode(&header), Err(Error::Version(version)));
    }
}

/// A header whose rows would not fit its group's chunks, each at most a
/// block once decoded, is refused, so a reader never allocates for rows the
/// chunks cannot hold.
#[test]
fn rows_wider_than_the_group_chunks_are_refused() {
    let rows = golden_rows();
    let mut part = write(&Schema::new(3, &[4, 1, 8], Layout::Row), 0, &borrow(&rows)).unwrap();
    let mut header = part.header.clone();
    seal(&mut part);
    header.blocks = part.header.blocks.clone();
    header.rows = CONTENT_SIZE as u64 / header.schema.width() as u64 + 1;
    assert_eq!(
        Header::decode(&header.encode()),
        Err(Error::Corrupt("block and chunk counts"))
    );
}

/// A header that claims more chunks than its data blocks can hold, so that
/// its rows pass the bound per chunk, is refused too.
#[test]
fn chunks_beyond_the_data_blocks_are_refused() {
    let rows = golden_rows();
    let mut part = write(&Schema::new(3, &[4, 1, 8], Layout::Row), 0, &borrow(&rows)).unwrap();
    let mut header = part.header.clone();
    seal(&mut part);
    let (width, columns) = (header.schema.width(), header.schema.widths.len());
    // The most chunks of one row group the data blocks have room for.
    let most = u64::from(header.data_blocks) * CONTENT_SIZE as u64 / (1 + columns + width) as u64;
    for (chunks, decodes) in [(most + 1, false), (most, true)] {
        header.chunks[0] = chunks as u32;
        header.rows = chunks * (CONTENT_SIZE / width) as u64;
        header.ordinal_index_blocks = header.entries().div_ceil(ENTRIES as u64) as u32;
        let blocks = header.data_blocks + header.key_index_blocks + header.ordinal_index_blocks;
        header.blocks = vec![part.header.blocks[0]; blocks as usize];
        let decoded = Header::decode(&header.encode());
        assert_eq!(decoded.is_ok(), decodes, "{chunks} chunks: {decoded:?}");
    }
}

#[test]
fn a_corrupted_chunk_is_refused() {
    let rows = golden_rows();
    let mut part = write(&Schema::new(3, &[4, 1, 8], Layout::Row), 0, &borrow(&rows)).unwrap();
    let header = seal(&mut part);
    part.blocks[0][7] ^= 1;
    assert_eq!(read(&header, &part.blocks, &[]), Err(Error::Checksum));
}

/// A part holds at most `BLOCKS_MAX` blocks; more rows are refused.
#[test]
fn too_many_rows_are_refused() {
    // The widest rows, two columns: one chunk, plain, so one data block,
    // each.
    let width = WIDTH_MAX - 1 - 2;
    let value = vec![0; width];
    let keys: Vec<[u8; 4]> = (0..=BLOCKS_MAX as u32).map(u32::to_be_bytes).collect();
    let rows: Vec<(&[u8], &[u8])> = keys.iter().map(|k| (&k[..], &value[..])).collect();
    let schema = Schema::new(0, &[(width - 8) as u16], Layout::Row);
    assert_eq!(write(&schema, 0, &rows).err(), Some(TooLarge));
}

/// A read of one value from a group chunk touches the chunk's version, the
/// codec ids and parameters of the columns before it, and its own value: a
/// bound set by the group's columns alone, the same for chunks of 1 row and
/// of thousands. The entries of a dictionary before it are skipped by their
/// size, never read.
#[test]
fn a_point_read_touches_bytes_independent_of_the_chunk_length() {
    let mut rng = SplitMix64(9);
    // 60 columns, of 1 to 20 bytes, every codec among them.
    let widths: Vec<u16> = (0..60).map(|i| [1, 2, 4, 8, 16, 3, 20][i % 7]).collect();
    for layout in [Layout::Row, Layout::Columnar] {
        let schema = Schema::new(1, &widths, layout.clone());
        let offsets: Vec<usize> = (0..schema.widths.len())
            .map(|c| schema.widths[..c].iter().map(|&w| usize::from(w)).sum())
            .collect();
        let width = |c: u16| usize::from(schema.widths[usize::from(c)]);
        for count in [1u32, 50, 5_000] {
            let pool: Vec<u8> = (0..5 * schema.width())
                .map(|_| rng.next_u64() as u8)
                .collect();
            let rows: Rows = (0..count)
                .map(|i| {
                    let pick = (rng.next_u64() % 5) as usize * schema.width();
                    let values = (0..schema.width())
                        .map(|b| match offsets.partition_point(|&o| o <= b) % 4 {
                            0 => rng.next_u64() as u8,
                            1 => pool[b],
                            2 => pool[b] ^ (rng.next_u64() % 8) as u8,
                            _ => pool[pick + b],
                        })
                        .collect();
                    (i.to_be_bytes().to_vec(), values)
                })
                .collect();
            let mut part = write(&schema, 0, &borrow(&rows)).unwrap();
            seal(&mut part);
            let h = &part.header;
            let entries = entries(&part);
            let mut k = h.key_chunks as usize;
            let mut most = 0;
            for (g, group) in schema.groups.iter().enumerate() {
                // The version, every column's id and parameters, then the
                // field of a value and a dictionary entry or a plain value.
                let bound = 1 + group.iter().map(|&c| 5 + width(c)).sum::<usize>() + 9 + 20;
                for e in &entries[k..k + h.chunks[g] as usize] {
                    let chunk = h.chunk(e, &part.blocks[e.block as usize]).unwrap();
                    for _ in 0..20 {
                        let c = group[(rng.next_u64() % group.len() as u64) as usize];
                        let r = (rng.next_u64() % u64::from(e.rows)) as usize;
                        let column = h.column(g, c, e.rows, chunk).unwrap();
                        let mut value = vec![0; width(c)];
                        column.get(r, &mut value).unwrap();
                        let at = offsets[usize::from(c)];
                        assert_eq!(value, rows[e.first as usize + r].1[at..at + width(c)]);
                        assert!(column.touched() <= bound, "{} > {bound}", column.touched());
                        most = most.max(column.touched());
                    }
                }
                k += h.chunks[g] as usize;
            }
            println!("{layout:?}, {count} rows: at most {most} bytes touched per value");
        }
    }
}
