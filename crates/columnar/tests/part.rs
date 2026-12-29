//! The part format of T1.3.1 (document 01 section 4): golden parts, round
//! trips over random schemas, chunk bounds and independence, determinism,
//! schema evolution and the version check; since T1.3.3 with nullable,
//! String and Bytes columns among them.

use granite_base::checksum::checksum;
use granite_columnar::codec::{Kind, Type, encode_values};
use granite_columnar::filter::{self, LINES_PER_BLOCK};
use granite_columnar::part::{
    BLOCKS_MAX, CHUNK_ROWS_MAX, CONTENT_SIZE, ENTRIES, Entry, Error, Header, Layout, Part, Refused,
    Rows, Schema, TARGET, WIDTH_MAX, write,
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

fn fixed(widths: &[u16]) -> Vec<Type> {
    widths.iter().map(|&w| Type::fixed(w)).collect()
}

/// Where each column starts in a row.
fn offsets(schema: &Schema) -> Vec<usize> {
    let mut at = 0;
    schema
        .columns
        .iter()
        .map(|t| {
            at += t.width();
            at - t.width()
        })
        .collect()
}

/// Column `c`'s value in `row`: `None` for a null, else a fixed-width value
/// without its flag, or a String or Bytes value's contents.
fn cell<'r>(schema: &Schema, c: usize, row: &'r [u8]) -> Option<&'r [u8]> {
    let (ty, at) = (schema.columns[c], offsets(schema)[c]);
    if ty.nullable && row[at] == 0 {
        return None;
    }
    let value = &row[at + usize::from(ty.nullable)..at + ty.width()];
    if ty.max().is_none() {
        return Some(value);
    }
    let u32 = |b: &[u8]| u32::from_le_bytes(b.try_into().unwrap()) as usize;
    Some(&row[schema.width() + u32(&value[..4])..][..u32(&value[4..])])
}

/// A row's values from each column's value, as the reader gives them: the
/// heap in column order, a null's flag and slot zero.
fn encode_row(schema: &Schema, cells: &[Option<&[u8]>]) -> Vec<u8> {
    let (mut row, mut heap) = (Vec::new(), Vec::new());
    for (ty, v) in schema.columns.iter().zip(cells) {
        if ty.nullable {
            row.push(u8::from(v.is_some()));
        }
        let rest = ty.width() - usize::from(ty.nullable);
        match (ty.max(), v) {
            (None, Some(v)) => row.extend_from_slice(v),
            (Some(_), Some(v)) => {
                row.extend((heap.len() as u32).to_le_bytes());
                row.extend((v.len() as u32).to_le_bytes());
                heap.extend_from_slice(v);
            }
            (_, None) => row.resize(row.len() + rest, 0),
        }
    }
    row.extend(heap);
    row
}

// Golden parts: one per layout, compared byte for byte with the committed
// text (each line a block's content in hex, trailing zeros left out: the
// header first, then blocks 0 on), and read back from it.

/// A `u32`, a `u8`, a `u64`, a Nullable(String(12)) and a Nullable(u16).
fn golden_schema(layout: Layout) -> Schema {
    let mut columns = fixed(&[4, 1, 8]);
    columns.push(Type {
        kind: Kind::String(12),
        nullable: true,
    });
    columns.push(Type {
        kind: Kind::Fixed(2),
        nullable: true,
    });
    Schema::new(3, &columns, layout)
}

fn golden_rows() -> Rows {
    let schema = golden_schema(Layout::Row);
    (0..5u64)
        .map(|i| {
            let text = ["é", "", "ab", "", "x€"][i as usize].as_bytes();
            let small = (300 * i as u16).to_le_bytes();
            let cells = [
                &(1_000 + i).to_le_bytes()[..], // _ts
                &(i as u32 * 7).to_le_bytes(),
                &[i as u8 % 2],
                &(u64::MAX - i).to_le_bytes(),
            ];
            let mut cells: Vec<Option<&[u8]>> = cells.into_iter().map(Some).collect();
            cells.push((i != 3).then_some(text));
            cells.push(i.is_multiple_of(2).then_some(&small[..]));
            (format!("key{i}").into_bytes(), encode_row(&schema, &cells))
        })
        .collect()
}

fn golden(layout: Layout, text: &str, file: &str) {
    let rows = golden_rows();
    let mut part = write(&golden_schema(layout), 1, &borrow(&rows)).unwrap();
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
    let layout = Layout::Groups(vec![vec![2, 4], vec![1, 0, 3]]);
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

/// A String value of at most `len` bytes, of characters of 1 to 4 bytes.
fn text(rng: &mut SplitMix64, len: usize) -> Vec<u8> {
    let mut s = String::new();
    loop {
        let c = ["a", "z", "é", "€", "😀"][(rng.next_u64() % 5) as usize];
        if s.len() + c.len() > len {
            return s.into_bytes();
        }
        s.push_str(c);
    }
}

/// A random schema of 1 to 100 columns, some nullable, String or Bytes,
/// and random rows for it.
fn random_part(rng: &mut SplitMix64, kind: u64) -> (Schema, Rows) {
    let columns = 1 + rng.next_u64() % 100;
    let types: Vec<Type> = (0..columns)
        .map(|_| {
            let nullable = rng.next_u64().is_multiple_of(2);
            let kind = match rng.next_u64() % 13 {
                0 => Kind::Fixed(1 + (rng.next_u64() % 600) as u16),
                10 => Kind::Fixed(1 + (rng.next_u64() % 40) as u16),
                11 => Kind::Bytes((rng.next_u64() % 300) as u32),
                12 => Kind::String((rng.next_u64() % 300) as u32),
                n => return Type::fixed(1 << (n % 6)),
            };
            Type { kind, nullable }
        })
        .collect();
    let layout = random_layout(rng, kind, columns as u16);
    let schema = Schema::new(rng.next_u64(), &types, layout);
    let count = match rng.next_u64() % 20 {
        0 => CHUNK_ROWS_MAX as u64 + rng.next_u64() % 10_000,
        _ => 1 + rng.next_u64() % 300,
    };
    // Keep a case to about a megabyte.
    let bound: u64 = schema.columns.iter().map(|t| t.bound()).sum();
    let count = count.min(1_000_000 / bound).max(1);
    let long = rng.next_u64().is_multiple_of(4);
    // Each column random, one value, or values close together, so that
    // every codec is chosen; and nulls now and then, never or always.
    let shapes: Vec<(u64, u8, u64)> = (0..schema.columns.len())
        .map(|_| (rng.next_u64() % 3, rng.next_u64() as u8, rng.next_u64() % 3))
        .collect();
    let rows = (0..count as u32)
        .map(|i| {
            let mut key = i.to_be_bytes().to_vec();
            let extra = if long { 524 } else { 1 + rng.next_u64() % 40 };
            key.extend((0..rng.next_u64() % extra).map(|_| rng.next_u64() as u8));
            let values: Vec<Option<Vec<u8>>> = schema
                .columns
                .iter()
                .zip(&shapes)
                .map(|(ty, &(shape, base, nulls))| {
                    let null = match nulls {
                        0 => rng.next_u64().is_multiple_of(2),
                        1 => true,
                        _ => false,
                    };
                    if ty.nullable && null {
                        return None;
                    }
                    let len = match ty.kind {
                        Kind::Fixed(w) => u64::from(w),
                        Kind::Bytes(max) | Kind::String(max) => {
                            rng.next_u64() % (u64::from(max) + 1)
                        }
                    };
                    if let Kind::String(_) = ty.kind {
                        return Some(text(rng, len as usize));
                    }
                    let byte = |_| match shape {
                        0 => rng.next_u64() as u8,
                        1 => base,
                        _ => base ^ (rng.next_u64() % 4) as u8,
                    };
                    Some((0..len).map(byte).collect())
                })
                .collect();
            let cells: Vec<Option<&[u8]>> = values.iter().map(|v| v.as_deref()).collect();
            (key, encode_row(&schema, &cells))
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
            let ty = |c: &u16| schema.columns[usize::from(*c)];
            let head = 1 + group.iter().map(|c| ty(c).ids()).sum::<usize>();
            // A row's bytes in the group: its columns and its contents.
            let size = |row: &[u8]| -> usize {
                group
                    .iter()
                    .map(|c| {
                        ty(c).width()
                            + ty(c).max().map_or(0, |_| {
                                cell(&schema, usize::from(*c), row).map_or(0, <[u8]>::len)
                            })
                    })
                    .sum()
            };
            let fits = |plain: usize, rows: usize| {
                if group.len() == 1 {
                    rows <= CHUNK_ROWS_MAX && head + plain <= CONTENT_SIZE
                } else {
                    plain <= TARGET
                }
            };
            let g = schema.groups.iter().position(|x| x == group).unwrap();
            for (i, e) in entries[k..k + chunks as usize].iter().enumerate() {
                assert!(e.length as usize <= schema.chunk_max(g));
                if group.len() == 1 {
                    assert!(e.rows as usize <= CHUNK_ROWS_MAX);
                } else {
                    assert!(e.length as usize <= 2 * TARGET);
                }
                let (first, n) = (e.first as usize, e.rows as usize);
                let plain: usize = rows[first..first + n].iter().map(|r| size(&r.1)).sum();
                assert!(e.length as usize <= head + plain);
                assert!(n == 1 || fits(plain, n));
                if i + 1 < chunks as usize {
                    assert!(!fits(plain + size(&rows[first + n].1), n + 1));
                }
            }
            k += chunks as usize;
        }

        // The bounds a tree reserves and sizes its buffers by.
        let n = rows.len() as u64;
        assert!(u64::from(h.key_chunks) <= Schema::key_chunks_max(n));
        assert!(h.entries() <= schema.chunks_max(n), "case {case}");
        assert!(
            part.blocks.len() as u64 <= schema.blocks_max(n),
            "case {case}"
        );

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
                let values = h.column(g, c, e.rows, chunk).unwrap();
                let mut value = Vec::new();
                for (r, (_, row)) in run.iter().enumerate() {
                    value.clear();
                    let present = values.get(r, &mut value).unwrap();
                    let expected = cell(&schema, usize::from(c), row);
                    assert_eq!(present.then_some(&value[..]), expected);
                }
            }
        }
    }
}

/// A part of format version 5 built by hand, field by field as document 01
/// section 4 gives them: schema version 1, a table of one `u32` column,
/// `row` layout, two rows, and a filter of one line. Read after the table gained a `u16` column with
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
    // One line, after 32 zero bytes: each key sets 6 bits, the top 9 bits of
    // the low 32 bits of its checksum, multiplied by 0x9e3779b9 after each.
    let mut filter = vec![0u8; 32 + 64];
    for key in [b"a", b"b"] {
        let mut x = checksum(key) as u32;
        for _ in 0..6 {
            let bit = (x >> 23) as usize;
            filter[32 + bit / 8] |= 1 << (bit % 8);
            x = x.wrapping_mul(0x9e37_79b9);
        }
    }
    let mut key_index = key_index;
    for b in [&mut data, &mut key_index, &mut ordinal, &mut filter] {
        b.resize(CONTENT_SIZE, 0);
    }
    let blocks = vec![data, key_index, ordinal, filter];
    let mut header = [
        le(5, 2),   // format version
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
        le(1, 4),   // filter blocks
        keys,       // key min, key max
        vec![0],    // _ts: fixed width, not nullable; width; bytes
        le(8, 4),
        le(11, 8),
        vec![0], // the u32 column
        le(4, 4),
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
    let old = Schema::new(1, &fixed(&[4]), Layout::Row);
    let rows = vec![
        (b"a".to_vec(), [le(10, 8), le(7, 4)].concat()),
        (b"b".to_vec(), [le(20, 8), le(8, 4)].concat()),
    ];
    let mut part = write(&old, 0, &borrow(&rows)).unwrap();
    assert_eq!((seal(&mut part), &part.blocks), (header.clone(), &blocks));

    let now = Schema::new(2, &fixed(&[4, 2]), Layout::Row);
    let decoded = Header::decode(&header).unwrap();
    assert_eq!(decoded.schema.version, 1);
    assert_eq!(decoded.schema.columns[..], now.columns[..2]);
    let added = 42u16.to_le_bytes();
    let expected: Rows = rows
        .into_iter()
        .map(|(k, v)| (k, [&v[..], &added].concat()))
        .collect();
    assert_eq!(read(&header, &blocks, &added).unwrap(), expected);
}

/// The defaults of added columns go before the heap, so the String values
/// still read where their slots say.
#[test]
fn added_columns_go_before_the_heap() {
    let rows = golden_rows();
    let schema = golden_schema(Layout::Row);
    let mut part = write(&schema, 0, &borrow(&rows)).unwrap();
    let header = seal(&mut part);
    let added = 42u16.to_le_bytes();
    let read = read(&header, &part.blocks, &added).unwrap();
    for ((_, before), (_, after)) in rows.iter().zip(&read) {
        let w = schema.width();
        assert_eq!(after[..w], before[..w]);
        assert_eq!(after[w..w + 2], added);
        assert_eq!(after[w + 2..], before[w..]);
    }
}

#[test]
fn an_unknown_version_is_refused() {
    let rows = golden_rows();
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
    let mut header = seal(&mut part);
    // Version 2 parts have address-bound blocks, version 3 parts no column
    // kinds and version 4 parts no filter; they are refused too.
    for version in [0u16, 1, 2, 3, 4, 6, u16::MAX] {
        header[..2].copy_from_slice(&version.to_le_bytes());
        assert_eq!(Header::decode(&header), Err(Error::Version(version)));
    }
}

/// A header block with a byte other than zero after its references is
/// refused, right after the last reference as in the block's last byte.
#[test]
fn a_byte_after_the_references_is_refused() {
    let rows = golden_rows();
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
    let header = seal(&mut part);
    let last = part.header.blocks.last().unwrap();
    let reference = [
        &last.address.to_le_bytes()[..],
        &last.checksum.to_le_bytes(),
    ]
    .concat();
    let end = header
        .windows(reference.len())
        .rposition(|w| w == reference)
        .unwrap()
        + reference.len();
    assert!(Header::decode(&header).is_ok());
    for at in [end, header.len() - 1] {
        let mut h = header.clone();
        h[at] = 1;
        assert_eq!(
            Header::decode(&h),
            Err(Error::Corrupt("zero after the references")),
            "a byte at {at}"
        );
    }
}

/// A header whose rows would not fit its group's chunks, each at most a
/// block once decoded, is refused, so a reader never allocates for rows the
/// chunks cannot hold.
#[test]
fn rows_wider_than_the_group_chunks_are_refused() {
    let rows = golden_rows();
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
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
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
    let mut header = part.header.clone();
    seal(&mut part);
    let width = header.schema.width();
    let least = 1 + header
        .schema
        .columns
        .iter()
        .map(|t| t.least())
        .sum::<usize>();
    // The most chunks of one row group the data blocks have room for.
    let most = u64::from(header.data_blocks) * CONTENT_SIZE as u64 / least as u64;
    for (chunks, decodes) in [(most + 1, false), (most, true)] {
        header.chunks[0] = chunks as u32;
        header.rows = chunks * (CONTENT_SIZE / width) as u64;
        header.ordinal_index_blocks = header.entries().div_ceil(ENTRIES as u64) as u32;
        header.filter_blocks = filter::lines(header.rows).div_ceil(LINES_PER_BLOCK as u64) as u32;
        let blocks = header.data_blocks
            + header.key_index_blocks
            + header.ordinal_index_blocks
            + header.filter_blocks;
        header.blocks = vec![part.header.blocks[0]; blocks as usize];
        let decoded = Header::decode(&header.encode());
        assert_eq!(decoded.is_ok(), decodes, "{chunks} chunks: {decoded:?}");
    }
}

/// An ordinal entry whose rows reach past the part's, even by wrapping
/// around, is refused before a reader adds to its first row.
#[test]
fn entries_past_the_parts_rows_are_refused() {
    let rows = golden_rows();
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
    seal(&mut part);
    let h = part.header.clone();
    let last = h.entries() - 1;
    let (block, at) = h.place(last);
    let entry = h.entry(last, &part.blocks[block]).unwrap();
    for (first, refused) in [
        (entry.first, false),
        (h.rows - u64::from(entry.rows) + 1, true),
        (u64::MAX, true),
    ] {
        let mut bytes = part.blocks[block].clone();
        bytes[at..at + 8].copy_from_slice(&first.to_le_bytes());
        assert_eq!(h.entry(last, &bytes).is_err(), refused, "first {first}");
    }
}

/// A header whose column has an unknown kind, or a fixed width over
/// 65,535 bytes, is refused.
#[test]
fn unknown_column_kinds_are_refused() {
    let rows = golden_rows();
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
    let header = seal(&mut part);
    // The first column after `_ts`, after the fixed fields and the keys.
    let at = 64 + 2 * 4 + 13;
    for (byte, size, rule) in [
        (3u8, 4u32, "a column of a known kind"),
        (0x83, 4, "a column of a known kind"),
        (0, WIDTH_MAX as u32, "a column's width"),
    ] {
        let mut h = header.clone();
        h[at] = byte;
        h[at + 1..at + 5].copy_from_slice(&size.to_le_bytes());
        assert_eq!(Header::decode(&h), Err(Error::Corrupt(rule)));
    }
}

#[test]
fn a_corrupted_chunk_is_refused() {
    let rows = golden_rows();
    let mut part = write(&golden_schema(Layout::Row), 0, &borrow(&rows)).unwrap();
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
    let schema = Schema::new(0, &fixed(&[(width - 8) as u16]), Layout::Row);
    assert_eq!(write(&schema, 0, &rows).err(), Some(Refused::TooLarge));
}

/// The writer refuses a String or Bytes value over its maximum and a
/// String value that is not UTF-8, and takes one of exactly the maximum.
#[test]
fn values_over_their_maximum_or_not_utf8_are_refused() {
    for kind in [Kind::Bytes(4), Kind::String(4)] {
        let ty = Type {
            kind,
            nullable: false,
        };
        let schema = Schema::new(0, &[ty], Layout::Row);
        let ts = 7u64.to_le_bytes();
        let row = |v: &[u8]| encode_row(&schema, &[Some(&ts), Some(v)]);
        let ok = row(b"abcd");
        assert!(write(&schema, 0, &[(b"k", &ok)]).is_ok());
        let long = row(b"abcde");
        assert_eq!(
            write(&schema, 0, &[(b"k", &long)]).err(),
            Some(Refused::TooLong)
        );
        let bad = row(b"a\xff");
        let result = write(&schema, 0, &[(b"k", &bad)]).err();
        assert_eq!(
            result,
            (kind == Kind::String(4)).then_some(Refused::NotUtf8)
        );
    }
}

/// A null's slot is zero in the value chunk whatever the row held there,
/// and the heap's order and spare bytes do not matter: rows built so give
/// the same part as the canonical rows, and their column chunks the same
/// bytes as `encode_values` given the values alone.
#[test]
fn equal_values_built_differently_give_equal_bytes() {
    let mut rng = SplitMix64(11);
    let types: Vec<Type> = (0..12)
        .map(|i| Type {
            kind: [Kind::Fixed(1 + i % 5), Kind::Bytes(9), Kind::String(9)][usize::from(i % 3)],
            nullable: i % 2 == 0,
        })
        .collect();
    let schema = Schema::new(0, &types, Layout::Columnar);
    // Rows of this schema: values random, about half of them null.
    let rows: Rows = (0..200u32)
        .map(|i| {
            let values: Vec<Option<Vec<u8>>> = schema
                .columns
                .iter()
                .map(|ty| {
                    if ty.nullable && rng.next_u64().is_multiple_of(2) {
                        return None;
                    }
                    let len = match ty.kind {
                        Kind::Fixed(w) => usize::from(w),
                        _ => (rng.next_u64() % 10) as usize,
                    };
                    Some(match ty.kind {
                        Kind::String(_) => text(&mut rng, len),
                        _ => (0..len).map(|_| rng.next_u64() as u8).collect(),
                    })
                })
                .collect();
            let cells: Vec<Option<&[u8]>> = values.iter().map(|v| v.as_deref()).collect();
            (i.to_be_bytes().to_vec(), encode_row(&schema, &cells))
        })
        .collect();
    // The same values with garbage in every null's slot, the heap in
    // reverse column order and spare bytes before it.
    let offsets = offsets(&schema);
    let messy: Rows = rows
        .iter()
        .map(|(key, row)| {
            let mut out = row[..schema.width()].to_vec();
            let mut heap = vec![0xee; 3];
            for (c, ty) in schema.columns.iter().enumerate().rev() {
                let slot = offsets[c] + usize::from(ty.nullable);
                match cell(&schema, c, row) {
                    None => out[slot..offsets[c] + ty.width()].fill(0xa5),
                    Some(v) if ty.max().is_some() => {
                        out[slot..slot + 4].copy_from_slice(&(heap.len() as u32).to_le_bytes());
                        heap.extend_from_slice(v);
                    }
                    Some(_) => {}
                }
            }
            out.extend(heap);
            (key.clone(), out)
        })
        .collect();
    assert_ne!(messy, rows);
    let mut a = write(&schema, 0, &borrow(&rows)).unwrap();
    let mut b = write(&schema, 0, &borrow(&messy)).unwrap();
    assert_eq!((seal(&mut a), &a.blocks), (seal(&mut b), &b.blocks));

    // Each column's chunk, after the chunk's version byte, is what
    // `encode_values` makes of the values alone.
    let h = &a.header;
    let entries = entries(&a);
    for (g, group) in schema.groups.iter().enumerate() {
        assert_eq!(h.chunks[g], 1);
        let e = entries[h.key_chunks as usize + g];
        let chunk = h.chunk(&e, &a.blocks[e.block as usize]).unwrap();
        let c = usize::from(group[0]);
        let values: Vec<Option<&[u8]>> = rows.iter().map(|(_, r)| cell(&schema, c, r)).collect();
        let mut expected = Vec::new();
        encode_values(schema.columns[c], &values, &mut expected).unwrap();
        assert_eq!(chunk[1..], expected, "column {c}");
    }
    assert_eq!(read(&seal(&mut b), &b.blocks, &[]).unwrap(), rows);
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
        let schema = Schema::new(1, &fixed(&widths), layout.clone());
        let offsets = offsets(&schema);
        let width = |c: u16| schema.columns[usize::from(c)].width();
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
                        let mut value = Vec::new();
                        assert!(column.get(r, &mut value).unwrap());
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

/// A part of several filter blocks, written by a writer built for twice its
/// rows: its filter is what `filter::build` gives for its keys, and each
/// filter block visits its own keys' hashes and those of the two buckets
/// at its ends, about twice a block's keys at most, never every key's.
#[test]
fn each_filter_block_visits_about_its_own_keys() {
    use granite_columnar::filter::LINES_START;
    use granite_columnar::writer::{Pass, Writer};
    let n: u64 = if cfg!(miri) { 30_000 } else { 330_000 };
    let schema = Schema::new(0, &fixed(&[1]), Layout::Row);
    let keys: Vec<[u8; 8]> = (0..n).map(|i| (i * 0x9e37_79b9).to_be_bytes()).collect();
    let mut keys = keys;
    keys.sort();
    let values = [0u8; 9];
    let mut writer = Writer::new(schema, 2 * n);
    writer.start(0);
    let (mut blocks, mut visits) = (Vec::new(), Vec::new());
    let mut content = vec![0; CONTENT_SIZE];
    let mut drain = |writer: &mut Writer| loop {
        let before = writer.work().hashes;
        let Some(index) = writer.block(&mut content) else {
            return;
        };
        visits.push((index, writer.work().hashes - before));
        blocks.push(content.clone());
    };
    for key in &keys {
        if !writer.key(key) {
            writer.seal().unwrap();
            drain(&mut writer);
            assert!(writer.key(key));
        }
    }
    writer.end().unwrap();
    drain(&mut writer);
    while let Pass::Group(_) = writer.pass() {
        for _ in &keys {
            if !writer.row_of(&values).unwrap() {
                writer.seal().unwrap();
                drain(&mut writer);
                assert!(writer.row_of(&values).unwrap());
            }
        }
        writer.end().unwrap();
        drain(&mut writer);
    }
    let h = writer.part();
    let first = (h.data_blocks + h.key_index_blocks + h.ordinal_index_blocks) as usize;
    let filters = h.filter_blocks as usize;
    assert!(cfg!(miri) || filters >= 3, "{filters} filter blocks");
    let lines = filter::lines(n);
    let expected = filter::build(keys.iter().map(|k| filter::hash(k)), lines).concat();
    let per_block = LINES_PER_BLOCK * 64;
    for j in 0..filters {
        let block = &blocks[first + j];
        assert!(block[..LINES_START].iter().all(|&b| b == 0));
        let want = &expected
            [(j * per_block).min(expected.len())..((j + 1) * per_block).min(expected.len())];
        assert_eq!(
            &block[LINES_START..LINES_START + want.len()],
            want,
            "filter block {j}"
        );
        assert!(block[LINES_START + want.len()..].iter().all(|&b| b == 0));
    }
    let keys_per_block = n.div_ceil(filters as u64);
    let visited: Vec<u64> = (visits.iter())
        .filter(|&&(i, _)| i as usize >= first)
        .map(|&(_, v)| v)
        .collect();
    assert_eq!(visited.len(), filters);
    for (j, &v) in visited.iter().enumerate() {
        assert!(
            v <= 2 * keys_per_block + keys_per_block / 10,
            "filter block {j} visits {v} hashes, {keys_per_block} keys a block"
        );
    }
    println!("{filters} filter blocks of {n} keys visit {visited:?} hashes");
}
