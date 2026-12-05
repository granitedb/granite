# T7.3.2 admin tool `granite inspect`: evidence

The tool is `crates/granite/src/inspect.rs` (subcommands, verify, the output format and its version), `crates/granite/src/inspect/disk.rs` (the read-only file and the `Storage` the crates read through), `crates/granite/src/inspect/output.rs` (text and JSON) and `crates/granite/src/inspect/sample.rs` (the sample data file's generator, test-only). The tests are the unit tests of `inspect.rs` and `crates/granite/tests/inspect.rs`.

The machine is an Apple M4 Pro laptop shared with other work; no timing below is a performance claim.

## The sample data file

`crates/granite/tests/data/sample.sectors` is a real data file, written by `sample::generate` through the storage and LSM crates' own write paths from seed `0x73373200`: `granite format`'s superblock, then 19 ops, each appended to the WAL and inserted into one of two trees, a flush every 4 ops and a checkpoint at ops 8 and 16. It holds 8 level-0 parts (a header and a data block each), a manifest log of 2 blocks, a free set of 1 block, the free set block the second checkpoint released, and 19 prepares, ops 17 to 19 after the last checkpoint.

The file is 2,148,007,936 bytes (its WAL alone is 1 GiB and its grid one 1 GiB growth step), so the committed file holds only its 45 sectors that are not zero (184,688 bytes); the tests expand it to a sparse file. The unit test `the_committed_sample_is_what_the_generator_writes` fails when the generator writes anything else, for example after a format change; `GRANITE_REGENERATE=1 cargo test -p granite` rewrites the sample and every expected output.

## Gates

### 1. Read-only: no write path, the hash unchanged after every subcommand, and a run on a read-only mount

- No write path: the file is opened with `File::open`, which opens it for reading only, and the `Storage` the crates read through (`disk::Disk`) stops the process on a write, an fsync or a growth.
- Test `each_subcommand_prints_its_expected_output_and_leaves_the_file_unchanged`: the checksum of every byte of the file is the same after each of the 22 runs (11 subcommand runs, text and JSON).
- The read-only mount, recorded on 2026-12-05 with the debug build of the branch, on the sample regenerated after data blocks came to carry their part's identity (T1.3.10) (`granite` below is `target/debug/granite`; `hdiutil`'s deprecation warnings left out). The sample was expanded onto a fresh APFS disk image attached read-write, which was then detached and attached read-only:

```
$ hdiutil create -size 4g -fs APFS -volname granite-ro -type SPARSE ro.sparseimage
$ hdiutil attach -nobrowse ro.sparseimage            # expand the sample to /Volumes/granite-ro/sample
$ hdiutil detach /Volumes/granite-ro
$ hdiutil attach -readonly -nobrowse ro.sparseimage
$ mount | grep granite-ro
/dev/disk9s1 on /Volumes/granite-ro (apfs, local, nodev, nosuid, read-only, journaled, noowners, nobrowse, mounted by ssenerg)
$ touch /Volumes/granite-ro/sample
touch: /Volumes/granite-ro/sample: Read-only file system
(exit 1)
$ shasum -a 256 /Volumes/granite-ro/sample
647fca5c0a37c28b1b65ea8a039908680529d4f6116f66727375b298dba3ae48  /Volumes/granite-ro/sample
$ granite inspect superblock /Volumes/granite-ro/sample | head -12
output_version: 1
command: superblock
superblock:
  record:
    cluster: 00000000000000006772616e69746500
    group: 7
    replica: 2
    version: 2
    sequence: 2
    view: 0
    log_view: 0
    commit_op: 16
(exit 0)
$ granite inspect wal /Volumes/granite-ro/sample | head -12
output_version: 1
command: wal
wal:
  slots: 1024
  head: 19
  head_checksum: 52b935acf69ec1ba7b24576225f51e50
  head_uncertain: false
  classes:
    clean: 19
    torn: 0
    corrupt: 0
    missing: 1005
(exit 0)
$ granite inspect manifest /Volumes/granite-ro/sample | head -12
output_version: 1
command: manifest
manifest:
  log_newest_first:
    - address: 19
      checksum: b0207eea586fc08e6bcfb8f13010fc1d
    - address: 9
      checksum: ff96d28f2488c598189bea90bba5bc35
  parts: 8
  levels:
    - tree: 0
      level: 0
(exit 0)
$ granite inspect free-set /Volumes/granite-ro/sample | head -12
output_version: 1
command: free-set
free_set:
  chain:
    - 20
  grid_blocks: 8192
  file_grid_blocks: 8192
  free: 8173
  acquired: 19
  acquired_ranges:
    - first: 1
      last: 9
(exit 0)
$ granite inspect verify /Volumes/granite-ro/sample
output_version: 1
command: verify
verify:
  damage: 0
  notices: 0
  findings: []
(exit 0)
$ granite inspect part /Volumes/granite-ro/sample 16 | head -12
output_version: 1
command: part
part:
  format: minimal part (document 01 section 3, Flush)
  manifest_entry:
    tree: 0
    level: 0
    header_address: 16
    header_checksum: f4b0e4cc4a241edfff0553288025ce50
    key_min: 000000000000000e
    key_max: 0000000000000019
    timestamp_min: 14
(exit 0)
$ granite inspect block /Volumes/granite-ro/sample 16
output_version: 1
command: block
block:
  address: 16
  offset: 1076232192
  acquired_in_free_set: true
  owner: header of part 16 (tree 0, level 0)
  type: 4
  expected_checksum: f4b0e4cc4a241edfff0553288025ce50
  verification: ok
(exit 0)
$ granite inspect block /Volumes/granite-ro/sample 10
output_version: 1
command: block
block:
  address: 10
  offset: 1075445760
  acquired_in_free_set: false
  owner: none
  content: a whole block left by an earlier write
(exit 0)
$ granite inspect verify --json /Volumes/granite-ro/sample
{
  "output_version": 1,
  "command": "verify",
  "verify": {
    "damage": 0,
    "notices": 0,
    "findings": []
  }
}
(exit 0)
$ shasum -a 256 /Volumes/granite-ro/sample
647fca5c0a37c28b1b65ea8a039908680529d4f6116f66727375b298dba3ae48  /Volumes/granite-ro/sample
$ hdiutil detach /Volumes/granite-ro                 # then the image was deleted
```

Block 10 is the free set block the first checkpoint wrote and the second released.

### 2. Each subcommand has a test against the committed sample with expected output

Same test: `superblock`, `wal`, `manifest`, `free-set`, `part` (the first part of the manifest), `block` (that part's header, the newest manifest log block, the free set block, the part's data block, and the grid's last block, a free one; so the owner labels of each kind are pinned) and `verify`, each in text and JSON, compared with `crates/granite/tests/data/inspect/<name>.<txt|json>`, with the expected exit code. Test `damage_makes_verify_exit_1` flips a bit in a part's header and requires the finding with its offset, its owner and severity `damage`, and exit code 1.

### 3. Verify finds a single flipped bit anywhere and names the zone, the address and the owner

Unit test `a_flipped_bit_anywhere_is_found_with_its_zone_address_and_owner`, seed `0x0f119b17` (252812055, printed by the test; `GRANITE_SEED=<n>` runs another): 10,000 positions, half drawn over the whole file and half over its sectors that hold data. For each, the bit is flipped in an in-memory copy of the sample, `verify` runs over the whole file, and the test requires a finding with the zone, the address (superblock copy, WAL slot or grid block) and the owner that the position has in the sound file, and, for a position in a block a structure names, severity `damage`. The sound sample gives no finding. The positions run on up to 8 threads, each on its own copy of the sample.

Recorded run (in `just check`, debug build, on the loaded laptop, on the sample regenerated after T1.3.10): passed, 10,000 positions within the 29 s the crate's unit tests took; by zone: grid 4,693, WAL prepares 4,638, superblock 450, WAL headers 219.

Its first run failed, at bit 2,775,885: a damaged header ring entry of an unused slot was reported in the prepare zone, because the check "the header ring names the slot's op" compared two absent ops as equal. That was fixed. With an injected bug, the check that a missing slot and the bytes after a clean prepare are zero removed, the test fails within seconds, for example `seed 252812055: bit 5373684137 (wal-prepares 640, unused slot) gave []`.

What verify checks, so that no byte is outside a check:

| Zone | Check |
|---|---|
| Superblock | each copy holds the record `superblock::open` chooses; a copy's checksum covers all its bytes but the checksum itself |
| WAL headers | each entry is zeros or a valid header (recovery's classification): a flip makes the entry damaged and its slot corrupt |
| WAL prepares | recovery's class of each slot; the bytes of a clean slot after its prepare and of a missing slot are zero |
| Grid, named blocks | read through the grid against the reference that names them |
| Grid, other blocks | zeros, or a whole block that matches its own checksum (left by an earlier write) |

A block whose checksum holds but whose content its decoder refuses (a writer's bug) is `damage` too: the tool decodes with the crates' fallible forms, `FreeSet::try_decode`, `manifest::Loader::try_decode` and `try_finish`, and `lsm::part::try_header` and `try_rows`, which the asserting decoders wrap (tests `a_chain_block_that_does_not_fit_is_an_error`, `a_malformed_log_is_an_error`, `malformed_blocks_are_errors`).

A finding on a structure is `damage`; bytes nothing owns, what a crash leaves (a torn slot) and a superblock copy that does not hold the record are `notice`s, since a crash or an older, longer prepare can leave them.

### 4. A crashed replica's file, with a torn WAL head and a damaged superblock copy

Test `a_crashed_replica_with_a_torn_head_and_a_damaged_copy_is_reported`: the sample with the first sector of op 20's prepare (of two sectors) written to its slot, as a crash after the first-sector write of an append leaves it, and a bit flipped in superblock copy 1. `superblock` shows copy 1 not holding the record and the record of checkpoint 16; `wal` shows the head at 19, not uncertain, slot 20 torn and no repair; `verify` exits 0 with notices for both and no damage; `manifest` and `free-set` show the checkpoint.

### 5. Used in at least one real debugging session

Open: no real debugging session has used it yet.

### 6. Output formats are versioned

Every output, text and JSON, starts with `output_version: 1` (`OUTPUT_VERSION`); the format is described in the module documentation of `inspect.rs`.

## Not yet shown

The session table (T2.2.9) and the pending-transaction tables (later phases) are in no data file yet, so the tool has no subcommand for them; the columnar part of document 01 section 4 is not written into a tree yet, so `part` reads the minimal part.
