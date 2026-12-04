# T2.2.6: full scrub of a 1 TiB grid at the default pace

Status: the period is stated by calculation and checked by a test. The
commit-latency cost of scrubbing needs real hardware, which
[06-testing-and-engineering.md](../../docs/06-testing-and-engineering.md)
section 0 defines as a production-like server, and stays open: a laptop does
not close it.

## The period

The scrubber (`granite_vsr::replica`, document 02 section 5, Grid repair)
reads one block each `SCRUB_INTERVAL`, 10 ms of the monotonic clock: 100
blocks, 12.5 MiB, a second.

| Quantity | Value |
|---|---|
| Grid block | 128 KiB (`FORMAT.grid_block_size`) |
| Blocks in 1 TiB | 2^40 / 2^17 = 8,388,608 |
| Pace | 1 block per 10 ms |
| Full scrub | 8,388,608 x 10 ms = 83,886 s = 23 h 18 min |

So a full scrub of a 1 TiB data file completes within 24 hours at the
default pace. The scrubber reads only the blocks the state names, so a grid
less than full scrubs faster; one read is in flight at a time, so a read
that takes longer than 10 ms slows it, which the real-hardware run below
must show does not happen.

The test that checks the arithmetic against the constants:

```bash
cargo test --locked -p granite-vsr a_full_scrub_of_a_tebibyte_takes_under_a_day
```

In the simulator, the `grid_repair` test
`a_damaged_block_nothing_reads_is_repaired_within_one_scrub_cycle` damages
one block that nothing reads and checks that it is whole again one cycle
(12 blocks x 10 ms) and one tick later.

## Commit-latency cost of scrubbing: open

To measure on real hardware: commit latency p50, p99 and p99.9 of a group of
3 under a steady write load, with the scrubber at its default pace over a
full grid, against the same run with the scrubber stopped. The scrubber
submits one read on the event loop's tick every 10 ms and checks it when it
completes, so the expected cost per replica is one 128 KiB device read and
one 128 KiB checksum per 10 ms.
