# T1.3.10 relocatable parts: evidence

The rules are in document 01 section 4 (Relocatable parts) and section 2 (the block header, verification). The code is in `crates/storage/src/grid.rs` (`seal`, `identify`, `verify`), `crates/lsm/src/part.rs` (`id`, `relocate`), `crates/lsm/src/tree.rs` and `compaction.rs` (identities of flushed and compacted data blocks, clipping in `Source::clip`). The tests are in `crates/lsm/tests/relocate.rs`, `crates/lsm/src/tree.rs` and `crates/storage/src/grid.rs`.

The machine is an Apple M4 Pro laptop (14 cores), shared with other work at high load; the timings below are laptop numbers, not real hardware.

## Gates

### 1. A part copied block by block to other addresses, with only its header rewritten, reads the same (1,000 random parts)

`copied_and_clipped_parts_read_as_their_model` in `crates/lsm/tests/relocate.rs`. Each of 1,000 cases flushes a random part through a real `Tree` (many short rows in one data block, or a few rows of 20 to 60 KB over several blocks), sealed and verified as the grid does. It copies the data blocks byte for byte to other addresses, checks that each copy has the same bytes and checksum, rewrites only the header with `part::relocate`, and compares every point read and scan of the copy with the part as written, and the part as written with a `BTreeMap` model. Each case runs at least 1,000 operations counting its inserts; three reads in four are point reads (a scan of one key), the rest scans with each bound absent, inclusive or exclusive. The seed is printed; `GRANITE_SEED=<n>` reruns one.

```
$ cargo test -p granite-lsm --test relocate -- --nocapture
seed 1899037456
test swapped_blocks_of_one_part_fail_verification ... ok
test a_block_of_another_part_fails_verification_even_with_the_same_index ... ok
1000 parts, 2411 blocks, 2762883 reads compared
test copied_and_clipped_parts_read_as_their_model ... ok
test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 373.95s
... 83.46s user 0.36s system 22% cpu 6:14.05 total
```

Under `cfg!(miri)` the test runs 1 case of 12 reads (0.69 s in the native proxy build with `--cfg miri`).

### 2. A block from part A placed where part B expects a block fails verification, even with the same index

`a_block_of_another_part_fails_verification_even_with_the_same_index` (`relocate.rs`): two trees write parts of the same rows; each data block of one, verified against the reference of the other's block of the same index, fails with `Mismatch`. `swapped_blocks_of_one_part_fail_verification`: two data blocks of one part swapped fail too. `a_part_block_is_bound_to_its_identity_not_its_address` (`grid.rs`): the same content with another part id or index has another checksum, and other block types stay bound to their address.

### 3. No block other than the part header contains a grid address

The block types: a part data block's header holds its part id and index, not its address (`grid::seal` writes no address for `BlockType::PartData`), and its content holds only rows; the header block holds the references. The test: `check_no_address_outside_the_header` in `relocate.rs`, run on every tenth case of gate 1, scans every eight bytes of every data block (header included) of the part as written and of each copy for any address of that part, its header's included. Rows are built so that no eight bytes read as such an address by chance (see `SKIP` and `base`).

### 4. With a clip range set, point reads and scans return only rows inside it

`copied_and_clipped_parts_read_as_their_model`: each case enters one to three copies of the part in level 1 of a manifest, each with its own key range, the ranges disjoint, their ends at keys of the part or at random keys (so a range may hold one row, none, or reach past the part's ends), and compares every point read and scan with the model restricted to that range.

### 5. Compacting a clipped part writes only the visible rows

`tree::tests::compacting_a_clipped_part_writes_only_its_visible_rows` (`crates/lsm/src/tree.rs`): a level-0 part of 300 rows is replaced in the manifest by a clipped entry (100..=199, 0..=51, 551..=10,000, and a range between two keys that shows no row), the tree compacts it into level 1, and the output holds exactly the visible rows, its key range is that of its rows, and nothing is written when no row is visible.

### 6. Documents

Document 01: section 2 (the type-5 header and why verification needs no address check for it), section 3 (the manifest key range is the visible range; compaction drops invisible rows), section 4 (Relocatable parts: the rules and how they keep the grids of a group byte-identical; Format, version 3), section 9 (the open point answered). Document 04: section 2 (clipped parts) and section 8 (the open point answered).

## Injected bugs

Each was applied to commit 8bd02aa1, run, and reverted. The patches and full outputs are kept outside the repository with the other notes of this card.

| Bug | Test that fails |
|---|---|
| Data blocks get no identity (the `identify` call in `Tree::step` removed) | `a_block_of_another_part_fails_verification_even_with_the_same_index`: `left: Ok(()) right: Err(Mismatch)` |
| Part blocks keep their address in the header, as in version 2 | `copied_and_clipped_parts_read_as_their_model`: `a data block is unchanged` (the copy's checksum differs) |
| A data block holds an address (its own, as part id) | `copied_and_clipped_parts_read_as_their_model`: `case 0: the data block at 5001 holds an address of its part` |
| Clipping ignored (`Source::clip` returns at once) | `compacting_a_clipped_part_writes_only_its_visible_rows`: `clipped to 100..=199` (rows 0, 2, ... in the output) |
