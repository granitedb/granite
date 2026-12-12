# T1.3.4: the primary-key filter

Status: accepted on 2026-12-11 with part format version 5. The numbers behind
it are development-machine numbers (`bench/results/t1-3-4-filter.md`); the
choice rests on the false-positive rates and the bytes a query reads, which do
not depend on the machine, and only the timings would change on real
hardware.

## Question

Which filter does a part keep over its primary keys, so that a point read
skips a part that cannot hold the key (document 01 section 4)? The card asks
for a split-block bloom filter and an evaluation of a ribbon filter as the
alternative, at about 10 bits per key (the format constant), with a fixed
hash, a deterministic build, a query that allocates nothing and reads at most
one cache line of the filter block, and a false-positive rate at or below
1.0% at 10 bits per key.

## Decision

A blocked bloom filter of 64-byte lines with 6 bits a key, all in one line
(the layout of RocksDB's "fast local bloom"), hashed with the format's
checksum, XXH3-128 with seed 0. Its layout is document 01 section 4,
Primary-key filter, version 1; it is part of part format version 5.

- **Not the split-block bloom filter the card names.** A split-block filter
  sets one bit in each of 8 words of a block. At 10 bits a key it misses the
  gate: 1.27% with Parquet's 256-bit blocks and 1.05% with 512-bit blocks
  of 8 64-bit words, measured over 10,000,000 absent keys (the expected
  rates, averaged over the Poisson load of a block, are 1.26% and 1.05%).
  The blocked filter with 6 free bits in a 512-bit line is expected at 0.96%
  and measured at 0.96% to 0.97%, for random keys and time-ordered ids. It keeps what the split-block layout is for: one
  cache line a query, no allocation, and a few multiplications for the bits.
- **Not a ribbon filter.** At the same space, a standard ribbon filter is far
  more accurate (0.20% with 9 result bits at 9.45 bits a key), but a query
  reads r 16-byte words (r result bits) in each of one or two blocks of the
  interleaved solution, 2 to 5 cache lines instead of one, which fails the
  gate on the access pattern, and takes about twice as long; the build is a
  Gaussian elimination, about 800 ns a key in the evaluation code against
  3 to 5 for the bloom filter, needs all the keys' hashes at once and may
  fail and retry with another seed (at 3% more slots than keys it failed 8
  seeds); and its space overhead depends on the key count.
  Its accuracy advantage matters less here than one cache line a probe: a
  point read that misses every filter probes up to seven of them (document 01
  section 4, Read paths), and the filter cache (T1.3.6) budgets bytes, which
  both kinds spend alike.
- **The hash is the checksum.** XXH3-128 is already in the format, written
  and tested against the reference (decision 0002), so the filter adds no
  hash function. Its high 64 bits pick the line and its low 32 bits the bits,
  so the two are independent.
- **The size is the format constant.** Filter bits per key (10) sizes the
  filter from the header's row count, rounded up to whole lines, so the
  header needs only the count of filter blocks, which the reader checks.

## Consequences

- A query is `Header::filter` (block and offset of the key's line) and
  `filter::contains` over those 64 bytes. Lines start 64 bytes into a block,
  so each is one cache line of a 64-byte-aligned buffer.
- The filter is about 1.25 bytes a row, at most a few percent of a part.
- A different bits-per-key, hash, seed or layout is a new filter version and
  a new part format version.
- Building the filter during flush and compaction, and checking it on a
  point read, come with T1.3.5, which has the tree write and read this part
  format; until then the tree writes the minimal part of document 01
  section 3. The writer, `part::write`, builds the filter, so a flush or a
  compaction that writes a part builds it.
