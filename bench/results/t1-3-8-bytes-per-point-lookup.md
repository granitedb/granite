# T1.3.8: bytes read per point lookup

Gate: "Bytes read per point lookup are recorded for the three layouts in a
report." The numbers are byte counts, not times: they depend only on the part
format and the read path, so a development machine gives the same numbers as
real hardware.

## Workload

[crates/columnar/tests/chunk_read.rs](../../crates/columnar/tests/chunk_read.rs),
`bytes_per_point_lookup`. For each table of 20, 50 and 100 fixed-width
columns at about 1 KiB a row (1,008 bytes with `_ts`, as in T1.3.7), and each
layout: `row`, `columnar`, and `groups` of two (`_ts` and the first five
columns hot, the rest cold), a part of 20,000 rows is written through the grid
to an in-memory device that counts every device read
(`crates/columnar/tests/common/device.rs`). Then 200 point lookups of random
rows each read, through `granite_columnar::read::ChunkRead`, the key chunk
holding the row's key and the chunk of every group the lookup needs: all
groups for the whole row, and the groups holding `_ts` and the first three
columns otherwise. The index blocks (key index, ordinal index) are taken as
cached, as document 01 section 4 expects, so they cost no device read. Every
returned row is compared with the row written.

"Bytes read" is the sum of the lengths of the device reads of one lookup.
Each chunk read is one device read of the chunk's sectors (4 KiB). The last
column gives what the same lookup would read if each chunk read fetched its
whole 128 KiB block.

## Results

- Commit: the one that adds this report.
- Apple M4 Pro, 14 cores, 24 GiB, macOS 27.0.1; rustc 1.96.1, release profile
  of the workspace.

```bash
cargo test --release --locked -p granite-columnar --test chunk_read -- --ignored --nocapture
```

| Columns | Layout | Columns read | Chunk reads | Bytes read: min | mean | max | One whole block per chunk |
|---|---|---|---|---|---|---|---|
| 20 | row | all | 2 | 65536 | 71577 | 73728 | 262144 |
| 20 | row | `_ts` and 3 | 2 | 65536 | 71577 | 73728 | 262144 |
| 20 | columnar | all | 22 | 1785856 | 2671165 | 2727936 | 2883584 |
| 20 | columnar | `_ts` and 3 | 5 | 323584 | 485068 | 499712 | 655360 |
| 20 | groups (5 hot, rest cold) | all | 3 | 90112 | 108298 | 110592 | 393216 |
| 20 | groups (5 hot, rest cold) | `_ts` and 3 | 2 | 53248 | 72499 | 73728 | 262144 |
| 50 | row | all | 2 | 65536 | 71700 | 73728 | 262144 |
| 50 | row | `_ts` and 3 | 2 | 65536 | 71700 | 73728 | 262144 |
| 50 | columnar | all | 52 | 479232 | 6561320 | 6660096 | 6815744 |
| 50 | columnar | `_ts` and 3 | 5 | 94208 | 487567 | 499712 | 655360 |
| 50 | groups (5 hot, rest cold) | all | 3 | 98304 | 107376 | 110592 | 393216 |
| 50 | groups (5 hot, rest cold) | `_ts` and 3 | 2 | 65536 | 71536 | 73728 | 262144 |
| 100 | row | all | 2 | 65536 | 71577 | 73728 | 262144 |
| 100 | row | `_ts` and 3 | 2 | 65536 | 71577 | 73728 | 262144 |
| 100 | columnar | all | 102 | 3751936 | 7790632 | 8708096 | 13369344 |
| 100 | columnar | `_ts` and 3 | 5 | 176128 | 329113 | 364544 | 655360 |
| 100 | groups (5 hot, rest cold) | all | 3 | 94208 | 107151 | 110592 | 393216 |
| 100 | groups (5 hot, rest cold) | `_ts` and 3 | 2 | 57344 | 71311 | 73728 | 262144 |

## Reading

- `row`: a lookup is two chunk reads, the key chunk and the row's chunk, each
  at most 32 KiB plus one row and up to one sector of slack: about 70 KiB
  instead of 256 KiB of whole blocks. The column count does not change it,
  because chunks of a multi-column group are cut by bytes, not rows.
- `groups(...)`: the hot group costs the same as `row` for the columns in it;
  the whole row adds one chunk per further group, about 36 KiB each here.
- `columnar`: a single-column chunk holds up to 8,192 rows, or as many as fit
  a block, so with narrow columns each chunk is up to a whole block and a
  partial read saves little: 2.6 MiB for a 20-column row, 7.4 MiB for a
  100-column one, against 2.8 and 12.8 MiB of whole blocks. A lookup of `_ts`
  and three columns reads four column chunks and the key chunk, 320 to 480
  KiB on average. This is the cost document 01 section 4 gives `columnar`
  for point reads; T1.3.7 measures what it means for G1.
