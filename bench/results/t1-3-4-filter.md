# T1.3.4 primary-key filter: evidence and comparison

The layout is in document 01 section 4 (Primary-key filter, version 1, and
Format, version 5). The choice is recorded in
`docs/decisions/t1-3-4-primary-key-filter.md`. The code is in
`crates/columnar/src/filter.rs` and `crates/columnar/src/part.rs` (the writer
builds the filter blocks; `Header::filter` names a key's line; a whole read
checks every key against the filter). The tests and the comparison are in
`crates/columnar/tests/filter.rs`.

The machine is an Apple M4 Pro laptop (14 cores, 24 GiB, macOS 27.0.1,
rustc 1.96.1), shared with other work at high load. The false-positive
rates and the bytes a query reads do not depend on the machine; the timings
are laptop numbers, not real hardware. Measured on the card's change on top
of 48a77c8b.

## Gates

### 1. Zero false negatives over 100,000,000 keys

`no_false_negatives`: 100,000,000 keys with `GRANITE_FULL=1` (1,000,000
otherwise), half random 16-byte keys and half time-ordered 16-byte ids,
inserted with `filter::build` and each looked up again.

```
$ GRANITE_FULL=1 cargo test --release --locked -p granite-columnar --test filter -- --nocapture
100000000 keys, 1953125 lines (10.000 bits a key), built in 2.852745125s, queried in 3.437816166s: 0 false negatives
test no_false_negatives ... ok
```

### 2. False-positive rate at 10 bits per key at or below 1.0%

`false_positive_rate_at_10_bits_a_key`: 9,999,872 keys (a multiple of 256,
so the filter is exactly 10 bits a key) and 10,000,000 absent keys, for
random keys and for time-ordered ids (millisecond timestamps in the high 64
bits, 1,000 ids a millisecond, the absent ids between the present ones).
The expected rate of the layout, averaged over the Poisson load of a line,
is 0.958%.

```
9999872 keys, 10000000 absent probes: random 0.9731%, time-ordered 0.9637%
test false_positive_rate_at_10_bits_a_key ... ok
```

Recorded values: **0.973% for random keys, 0.964% for time-ordered ids.**
The comparison below, with other random keys, gives 0.966%.

### 3. Comparison of the filter kinds

`compare`, an ignored test that runs in the release profile. The same
9,999,872 present and 10,000,000 absent keys go to each filter. Times are
nanoseconds a key, without the hashing, which every kind shares (the format's
128-bit checksum). The split-block filters are Parquet's layout (8 words,
one bit each, its salt constants). The ribbon filter is a standard ribbon of
128-bit coefficient rows, built by on-the-fly Gaussian elimination and
stored interleaved in blocks of 128 slots, with 5% more slots than keys,
the least of 3%, 5%, 8% and 12% that banded within 8 seeds; at 3% it did
not, and its build time counts those attempts. It is evaluation code, not
tuned; its build time would come down with work, its
bytes a query reads would not.

```
$ cargo test --release --locked -p granite-columnar --test filter compare -- --ignored --nocapture
```

Random keys:

| Filter | Bits a key | False positives | Build ns a key | Query ns a key (absent) | Bytes a query reads |
|---|---:|---:|---:|---:|---:|
| blocked bloom, 512-bit lines, 6 bits (the format's) | 10.000 | 0.9662% | 5.0 | 13.1 | 64 |
| split-block bloom, 512-bit blocks, 8 words | 10.000 | 1.0485% | 5.6 | 14.7 | 64 |
| split-block bloom, 256-bit blocks, 8 words | 10.000 | 1.2651% | 5.6 | 15.1 | 32 |
| standard ribbon, w = 128, r = 7, 5% slots over keys | 7.350 | 0.7801% | 824.8 | 22.7 | 112 to 224 |
| standard ribbon, w = 128, r = 9, 5% slots over keys | 9.450 | 0.1959% | 808.6 | 26.2 | 144 to 288 |

Time-ordered ids:

| Filter | Bits a key | False positives | Build ns a key | Query ns a key (absent) | Bytes a query reads |
|---|---:|---:|---:|---:|---:|
| blocked bloom, 512-bit lines, 6 bits (the format's) | 10.000 | 0.9637% | 3.4 | 11.2 | 64 |
| split-block bloom, 512-bit blocks, 8 words | 10.000 | 1.0485% | 6.5 | 15.0 | 64 |
| split-block bloom, 256-bit blocks, 8 words | 10.000 | 1.2620% | 5.7 | 14.3 | 32 |
| standard ribbon, w = 128, r = 7, 5% slots over keys | 7.350 | 0.7849% | 822.4 | 24.3 | 112 to 224 |
| standard ribbon, w = 128, r = 9, 5% slots over keys | 9.450 | 0.1948% | 826.4 | 27.6 | 144 to 288 |

Neither split-block layout meets gate 2 at 10 bits a key; the blocked bloom
filter does, at the same one cache line a query. The ribbon filter is the
most accurate per bit, but a query reads r 16-byte words in each of one or
two interleaved blocks, 2 to 5 cache lines, so it fails gate 5. The decision
record gives the choice and the reasons.

### 4. Byte-identical filter on Linux x86-64 and macOS ARM

`golden_filter`: the filter of 2,560 keys (text keys and big-endian
integers alternating), 50 lines, compared with
`crates/columnar/tests/golden/filter.hex`, one line of hex a filter line.
The three part golden files (`row.hex`, `columnar.hex`, `groups.hex`) hold
whole version-5 parts, filter blocks included.
`the_same_keys_give_the_same_filter_from_the_writer` checks that two parts of
the same keys with different schemas, levels and values have the same filter
blocks, equal to `filter::build` of the keys. The files were blessed on
macOS ARM; the CI run on Linux x86-64 compares the same files. Nothing in
the hash, the line or the bits depends on byte order or word size
(`filter.rs` module documentation).

### 5. A query reads at most one cache-line-sized piece of the filter block

By construction: a key's hash names one line (`Header::filter` gives the
block and the offset), and `filter::contains` takes that one 64-byte line,
`&[u8; 64]`, and nothing else. Lines start 32 bytes into a block's content,
after the 32-byte grid header, so each starts at a multiple of 64 bytes of
the block. The query allocates nothing.

`a_query_reads_one_cache_line_of_a_part`: a part of 300,000 rows (three
filter blocks). For 600,000 queries, a third for keys of the part, it checks
that the block named is a filter block, that the line starts at a multiple
of 64 bytes of the block, and that the answer is the same when every other
byte of the block is flipped. Every key of the part passes; fewer than 1% of
absent keys pass. A part with one line cleared is refused by a whole read
with `the filter holds every key`.

### 6. Hash, seed and layout in document 01, with a version

Document 01 section 4: Primary-key filter, version 1 (size, hash and seed,
line, bits, query, the writer and the reader), and Format, version 5 (the
filter blocks, the header field at offset 60, the reader's checks).

## Other checks

- `a_wrong_filter_block_count_is_refused`: a header whose filter block count
  does not match its rows is refused (`block and chunk counts`).
- `filter::tests`: the layout constants and one key's bits from the spec's
  arithmetic.
- The part tests refuse version 4 parts, which have no filter.
