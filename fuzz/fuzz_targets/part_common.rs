//! The small random part of `part_read` and `chunk_read`, from a seed: a
//! layout, 1 to 8 columns, each of 1 to 15 bytes, now and then up to 2,000,
//! or (since T1.3.3) a Nullable of 1 to 15 bytes, or a String or Bytes of
//! up to 64 bytes, nullable or not; and 1 to 300 rows with keys of up to 9,
//! 65 or 528 bytes, about a third of each nullable column's values null.

use granite_columnar::codec::{Kind, Type};
use granite_columnar::part::{Layout, Schema};
use granite_io::memory::SplitMix64;

pub fn random_part(rng: &mut SplitMix64) -> (Schema, Vec<(Vec<u8>, Vec<u8>)>) {
    let columns = 1 + rng.next_u64() % 8;
    let types: Vec<Type> = (0..columns)
        .map(|_| {
            let nullable = rng.next_u64().is_multiple_of(2);
            let max = (rng.next_u64() % 65) as u32;
            match rng.next_u64() % 19 {
                // Now and then a wide column, so a single-column group
                // needs several chunks and the data several blocks.
                0 => Type::fixed(1 + (rng.next_u64() % 2_000) as u16),
                16 => Type {
                    kind: Kind::Fixed(1 + (rng.next_u64() % 15) as u16),
                    nullable: true,
                },
                17 => Type {
                    kind: Kind::Bytes(max),
                    nullable,
                },
                18 => Type {
                    kind: Kind::String(max),
                    nullable,
                },
                n => Type::fixed(n as u16),
            }
        })
        .collect();
    let layout = match rng.next_u64() % 3 {
        0 => Layout::Row,
        1 => Layout::Columnar,
        _ => Layout::Groups(
            vec![
                (0..columns as u16).step_by(2).collect(),
                (1..columns as u16).step_by(2).collect(),
            ]
            .into_iter()
            .filter(|g: &Vec<u16>| !g.is_empty())
            .collect(),
        ),
    };
    let schema = Schema::new(rng.next_u64(), &types, layout);
    // Long keys make several key chunks.
    let key_max = [8, 64, 527][rng.next_u64() as usize % 3];
    let rows = (0..1 + rng.next_u64() % 300)
        .map(|i| {
            let mut key = (i as u16).to_be_bytes().to_vec();
            key.extend((0..rng.next_u64() % key_max).map(|_| rng.next_u64() as u8));
            // The row encoding: the columns, then the heap of the String
            // and Bytes values in column order.
            let (mut row, mut heap) = (Vec::new(), Vec::new());
            for ty in &schema.columns {
                let null = ty.nullable && rng.next_u64().is_multiple_of(3);
                let rest = ty.width() - usize::from(ty.nullable);
                if ty.nullable {
                    row.push(u8::from(!null));
                }
                match ty.max() {
                    _ if null => row.resize(row.len() + rest, 0),
                    None => row.extend((0..rest).map(|_| rng.next_u64() as u8)),
                    Some(max) => {
                        let len = rng.next_u64() % (u64::from(max) + 1);
                        let value: Vec<u8> = match ty.kind {
                            Kind::String(_) => (0..len)
                                .map(|_| b'a' + (rng.next_u64() % 26) as u8)
                                .collect(),
                            _ => (0..len).map(|_| rng.next_u64() as u8).collect(),
                        };
                        row.extend((heap.len() as u32).to_le_bytes());
                        row.extend((value.len() as u32).to_le_bytes());
                        heap.extend(value);
                    }
                }
            }
            row.extend(heap);
            (key, row)
        })
        .collect();
    (schema, rows)
}
