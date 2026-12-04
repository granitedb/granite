# T1.3.2: codec throughput and compression ratio

Gate: "Encode and decode throughput and compression ratio on three reference
data sets are recorded in a report." Development-machine numbers; the
compression ratios and the codec choices are exact, since they depend only
on the data, while the throughputs depend on the machine and its load.

## Workload

[crates/columnar/tests/codec.rs](../../crates/columnar/tests/codec.rs),
`throughput`. Three data sets, generated from seed 4 by `reference_sets`, each
1,000 column chunks of 8,192 values (`chunk_rows_max`, a single-column group's
chunk), 64 MiB plain per set:

- **timestamps u64**: nanosecond commit timestamps as in `_ts`, ascending from
  1.7e18. A batch of about 200 rows shares one timestamp (each row starts a
  new batch with probability 1/200), and batches are 0 to 1 ms apart. This
  models the hidden `_ts` column and other time columns written in commit
  order.
- **amounts i64**: signed amounts in cents. Each is a uniform number below
  10^(d+1), where d is uniform from 0 to 7, so magnitudes are spread
  logarithmically from 1 to 10^8, with debits and credits equally likely.
  This models the transfer amounts and balance changes of a ledger.
- **currencies fixed bytes 8**: one of 40 five-letter codes, padded
  with zeros to 8 bytes. The index is the smallest of three uniform draws, so
  the first codes are far more frequent. This models a low-cardinality
  category column.

Each row of the table encodes all 1,000 chunks with the choice rule
(`encode`, "rule") or with one codec forced (`encode_as`). It then decodes
them all, comparing each with its input, and reads 1,000,000 values at random
chunks and rows (`Column::parse` then `Column::get` per value).
- Ratio: plain bytes over encoded bytes, codec ids and parameters included.
- Encode and decode MB/s: plain megabytes (10^6 bytes) per second.
- ns per random read: the time of one parse and one get, which includes a
  cache miss on a random chunk of the 64 MiB, and the random draws.
- The last column counts the chunks the rule gave each codec, ids 0 to 3.

All four codecs are scalar, one value at a time. Decoding plain is a copy;
the others extract one packed field at a time (about 1 GB/s here).
Accelerated versions are later work (T1.3.2, "Work").

## Results

- Commit c6067f1 (the codec code of this report's commit).
- Apple M4 Pro, 14 cores, 24 GiB, macOS 27.0.1; rustc 1.96.1, release profile
  of the workspace (assertions and overflow checks on).
- Load: shared with two other sessions' work and this card's own fuzz jobs,
  each run of which holds the load lock. The measurement held the lock too,
  so no fuzz ran during it, but other sessions' unlocked work did. The load
  average was 18.3 at the start and 20.8 at the end.

```bash
cargo test --release --locked -p granite-columnar --test codec throughput -- --ignored --nocapture
```

Run 1 of 3:

| Data set | Codec | Ratio | Encode MB/s | Decode MB/s | ns per random read | Chunks per codec id 0-3 |
|---|---|---|---|---|---|---|
| timestamps u64 | rule | 10.22 | 190 | 1034 | 38.0 | [0, 0, 0, 1000] |
| timestamps u64 | Plain | 1.00 | 404 | 10325 | 35.4 | [0, 0, 0, 0] |
| timestamps u64 | FixedWidth | 2.08 | 344 | 1115 | 56.7 | [0, 0, 0, 0] |
| timestamps u64 | FrameOfReference | 2.58 | 344 | 1100 | 56.2 | [0, 0, 0, 0] |
| timestamps u64 | Dictionary | 10.22 | 196 | 1051 | 32.0 | [0, 0, 0, 0] |
| amounts i64 | rule | 2.28 | 137 | 1187 | 55.3 | [0, 0, 1000, 0] |
| amounts i64 | Plain | 1.00 | 151 | 20268 | 36.3 | [0, 0, 0, 0] |
| amounts i64 | FixedWidth | 2.00 | 139 | 1181 | 60.8 | [0, 0, 0, 0] |
| amounts i64 | FrameOfReference | 2.28 | 136 | 1085 | 56.9 | [0, 0, 0, 0] |
| amounts i64 | Dictionary | 1.08 | 56 | 877 | 85.8 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | rule | 10.15 | 123 | 945 | 31.5 | [0, 0, 0, 1000] |
| currencies fixed bytes 8 | Plain | 1.00 | 271 | 19725 | 35.7 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | FixedWidth | 1.60 | 238 | 1104 | 59.2 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | FrameOfReference | 1.94 | 235 | 1102 | 56.3 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | Dictionary | 10.15 | 126 | 1019 | 32.3 | [0, 0, 0, 0] |

Runs 2 and 3 gave the same ratios and choices; the throughputs vary by up to
20% between runs:

| Data set | Codec | Ratio | Encode MB/s | Decode MB/s | ns per random read | Chunks per codec id 0-3 |
|---|---|---|---|---|---|---|
| timestamps u64 | rule | 10.22 | 193 | 1049 | 32.7 | [0, 0, 0, 1000] |
| timestamps u64 | Plain | 1.00 | 408 | 10216 | 36.6 | [0, 0, 0, 0] |
| timestamps u64 | FixedWidth | 2.08 | 347 | 1111 | 62.6 | [0, 0, 0, 0] |
| timestamps u64 | FrameOfReference | 2.58 | 347 | 1102 | 52.8 | [0, 0, 0, 0] |
| timestamps u64 | Dictionary | 10.22 | 201 | 1088 | 39.9 | [0, 0, 0, 0] |
| amounts i64 | rule | 2.28 | 136 | 1137 | 59.6 | [0, 0, 1000, 0] |
| amounts i64 | Plain | 1.00 | 147 | 19904 | 37.1 | [0, 0, 0, 0] |
| amounts i64 | FixedWidth | 2.00 | 136 | 1167 | 61.8 | [0, 0, 0, 0] |
| amounts i64 | FrameOfReference | 2.28 | 139 | 1177 | 60.9 | [0, 0, 0, 0] |
| amounts i64 | Dictionary | 1.08 | 59 | 983 | 83.8 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | rule | 10.15 | 136 | 1089 | 39.0 | [0, 0, 0, 1000] |
| currencies fixed bytes 8 | Plain | 1.00 | 277 | 18371 | 38.0 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | FixedWidth | 1.60 | 243 | 1163 | 63.8 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | FrameOfReference | 1.94 | 246 | 1121 | 62.1 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | Dictionary | 10.15 | 130 | 1043 | 37.7 | [0, 0, 0, 0] |
| timestamps u64 | rule | 10.22 | 202 | 1067 | 34.2 | [0, 0, 0, 1000] |
| timestamps u64 | Plain | 1.00 | 421 | 10745 | 37.0 | [0, 0, 0, 0] |
| timestamps u64 | FixedWidth | 2.08 | 348 | 1142 | 60.9 | [0, 0, 0, 0] |
| timestamps u64 | FrameOfReference | 2.58 | 352 | 1111 | 58.6 | [0, 0, 0, 0] |
| timestamps u64 | Dictionary | 10.22 | 208 | 1122 | 28.7 | [0, 0, 0, 0] |
| amounts i64 | rule | 2.28 | 141 | 1104 | 59.5 | [0, 0, 1000, 0] |
| amounts i64 | Plain | 1.00 | 118 | 16000 | 45.5 | [0, 0, 0, 0] |
| amounts i64 | FixedWidth | 2.00 | 109 | 1127 | 63.5 | [0, 0, 0, 0] |
| amounts i64 | FrameOfReference | 2.28 | 134 | 1089 | 56.5 | [0, 0, 0, 0] |
| amounts i64 | Dictionary | 1.08 | 57 | 754 | 87.2 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | rule | 10.15 | 115 | 769 | 28.6 | [0, 0, 0, 1000] |
| currencies fixed bytes 8 | Plain | 1.00 | 264 | 19600 | 46.1 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | FixedWidth | 1.60 | 210 | 1113 | 69.7 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | FrameOfReference | 1.94 | 218 | 1040 | 66.4 | [0, 0, 0, 0] |
| currencies fixed bytes 8 | Dictionary | 10.15 | 105 | 466 | 36.8 | [0, 0, 0, 0] |

## Reading

- The rule picks the shortest encoding. It chose the dictionary for every
  timestamp chunk (10.2x, about 41 distinct timestamps per chunk) and every
  currency chunk (10.2x), and frame of reference for every amounts chunk
  (2.3x: 28 bits a value instead of 64, the reference starting the arc below
  the most negative amount). Fixed-width needs whole bytes, so it loses to
  frame of reference except when the bits needed are a multiple of 8.
- Encoding costs about as much for every codec, 110 to 420 MB/s, because the
  rule sorts the chunk's values twice (for the reference and for the
  dictionary) whichever codec it picks.
- A random read of one value costs 30 to 90 ns, the same order for every
  codec. It is dominated by the cache miss on a random chunk, not by the
  codec, and it does not grow with the chunk's rows: the counter tests
  `a_read_touches_bytes_independent_of_the_chunk_length` (tests/codec.rs) and
  `a_point_read_touches_bytes_independent_of_the_chunk_length` (tests/part.rs)
  show that the bytes touched are bounded by the group's columns alone.
- Version 2 of the part format against T1.3.8's report: rerun at c6067f1,
  `bytes_per_point_lookup` prints the same table as
  [t1-3-8-bytes-per-point-lookup.md](t1-3-8-bytes-per-point-lookup.md). Its
  column values are random bytes, for which the rule keeps plain, and the
  chunk header adds 1 byte plus 1 per column, which the rounding to 4 KiB
  sectors absorbs. Compressible columns make chunks shorter, and so reads
  smaller.

## Injected bugs

Each patch in [t1-3-2-bugs/](t1-3-2-bugs/) breaks one rule. Each was applied
at c6067f1, then the codec and part tests ran with
`cargo test --locked -p granite-columnar --test codec --test part`, and the
patch was reverted:

| Patch | What it breaks | Caught by |
|---|---|---|
| `reference-ignores-wrap.patch` | the reference is always the smallest unsigned value, never the start of a wrapping arc | `the_frame_reference_at_the_edges` (i8 -128 and 127 took 8 bits, not 1), `golden_encodings` |
| `choice-picks-longest.patch` | the rule takes the longest encoding | `every_codec_round_trips_every_fixed_width_type`, `the_frame_reference_at_the_edges`, `golden_encodings` (the choice is no longer the shortest) |
| `field-end-rounded-down.patch` | a packed field read stops a byte short | every codec test: wrong values at a row, and touched-byte counts wrong |
| `dictionary-index-unchecked.patch` | an index beyond the entries is not refused | `corrupt_column_chunks_are_refused` (a panic, not `Error::Corrupt`); `codec_dictionary` from an empty corpus found the panic in under 120 s |
| `skip-decodes-columns.patch` | reaching a column decodes the columns before it | `a_point_read_touches_bytes_independent_of_the_chunk_length` (9,953 bytes touched against a bound of 790) |
