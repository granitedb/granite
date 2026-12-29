# 01. Storage engine

One data file per shard. Everything a shard persists lives in it. All numeric constants here are initial values to be benchmarked in phase 1, and are fixed at cluster format time.

## 1. Fault model

The engine must tolerate, on any single replica:
- crash at any instant, including mid-write (torn writes),
- bit rot in any sector,
- misdirected writes and reads (right data, wrong place),
- lost writes that were acknowledged by the device,
- latent sector errors and slow I/O.

It does this by never trusting a block without verifying a checksum that is stored somewhere other than the block itself, and by repairing from other replicas. A replica that cannot repair stops rather than serving doubtful data.

## 2. Data file layout

Opened with `O_DIRECT | O_DSYNC`, sector size 4096. The fixed zones are preallocated at format time. The grid grows on demand in fixed steps (initially 1 GiB) up to a configured limit. Growth is triggered by the free set running low, which is a deterministic function of the ops applied, so all replicas grow at the same op. The limit is a per-group setting stored in the metadata group, identical for all replicas; at the limit the group rejects writes with `no_space` rather than diverging.

Encryption at rest is delegated to the operating system or volume (LUKS, encrypted cloud volumes). The database does not encrypt blocks.

| Zone | Contents | Size |
|---|---|---|
| Superblock | 4 copies of the root record | 4 x 64 KiB |
| WAL headers | Ring of prepare headers, one 256-byte header per slot | slots x 256 B |
| WAL prepares | Ring of full prepares | slots x 1 MiB |
| Grid | Fixed-size blocks, everything else | rest of file |

Client sessions and their last replies live in an internal LSM tree, not a dedicated zone.

The zones follow each other in the order of the table, with no gap, so the grid starts at a fixed offset and the file ends where the grid ends. `granite_storage::layout::zones` is the one function that computes every offset and size; the backends take their zone sizes from it, a compile-time assertion keeps every zone sector-aligned, and a test compares it with this table.

`granite format --cluster <id> --group <id> --replica <index> <path>` creates the data file. It refuses, changing nothing, if anything exists at the path. It writes the superblock zone (every copy holding the initial record below) and zeros over both WAL zones, so their space is allocated at format time and a later WAL write cannot fail for lack of room, then makes the file and its directory entry durable. The grid starts empty and gets its first step at the first op the replica applies, when the free set is found low.

The grid size is a whole number of growth steps, and so is the limit. When the free set runs low the grid grows by exactly one step; at the limit it cannot, and the write that needed a block gets `no_space`. The storage crate names neither the clock nor the file system's free space (`tools/lint.py`), so growth cannot depend on them.

Before each op it applies, the replica asks the free set whether the grid must grow. The free set is low when fewer than an eighth of a step of blocks (1,024) are free outside reservations (`free_set::GROW_BELOW`, to be tuned with compaction's worst case and the blocks held for the manifest's checkpoint); the decision reads only the free set, so it is a function of the ops applied. When it is low, `FreeSet::growth` returns the grid size one step up; the replica submits `Storage::grow_grid` with it and waits for its completion before applying the op. The growth makes the grid zone at least the new size, with the space allocated rather than a hole (`fallocate` on Linux, `F_PREALLOCATE` on macOS), so a later write cannot fail for lack of room, the new bytes zero and the size durable; a file already longer, as a crash after an earlier growth can leave it, is not shortened. Once it completes, `FreeSet::grown` adds the step's blocks to the set. A failed growth stops the process, as a failed write does (decision 0003). The free set records its grid size, so a replica that recovers an earlier checkpoint grows again at the same op as it replays.

Initial constants, to be tuned by benchmark in phase 1. They are format constants: stored in the superblock, and a data file whose stored values differ from the binary's is refused. Their home is `crates/base/src/constants.rs`; a test compares this table with it.

| Constant | Value |
|---|---|
| Sector size | 4 KiB |
| WAL slots | 1,024 |
| Message size, header included | 1 MiB |
| Grid block size | 128 KiB |
| Grid growth step | 1 GiB |
| Pipeline depth (document 02 section 3) | 8 |
| Compaction interval | 32 ops |
| Checkpoint interval | 960 ops |
| Client sessions per group (document 02 section 7) | 16,384 |
| LSM level growth factor | 8 |
| Chunk size target, multi-column groups | 32 KiB |
| Rows per chunk, single-column groups | 8,192 |
| Filter bits per key | 10 |

The checkpoint interval is a multiple of the compaction interval, so a checkpoint falls between compaction beats, and it is smaller than the WAL slots minus the pipeline depth minus one compaction interval, so the WAL never overwrites a prepare the next checkpoint still needs (section 7).

### Superblock

Holds: cluster id, group id, replica index, format version, VSR state (view, log view, the headers of the log installed with log view (document 02 section 4), commit op, checkpoint op), checkpoint references (manifest root block, free-set blocks, client-session table block), each with address and checksum. Written as 4 copies in sequence, each with its own checksum and a sequence number. On open, the highest sequence number with a valid quorum of copies wins. A superblock update is the atomic commit point of a checkpoint.

Format version 2. `granite format` writes sequence number 0, zero VSR state and zero references (address 0 is no block). Each copy is 64 KiB, little-endian; `C` is 48 plus 8 per format constant:

| Offset | Field |
|---|---|
| 0 | Checksum of bytes 16 to the end of the copy, 128 bits |
| 16 | Cluster id, `u128` |
| 32 | Format version, `u32` |
| 36 | Group id, `u32` |
| 40 | Replica index, `u8` |
| 41 | Copy index, 0 to 3, `u8` |
| 42 | Zero, 6 bytes |
| 48 | The format constants (`granite_base::constants::FORMAT`), each a `u64`, in declaration order |
| C | Sequence number, `u64` |
| C + 8 | View, `u32` |
| C + 12 | Log view, `u32` |
| C + 16 | Commit op, `u64` |
| C + 24 | Checkpoint op, `u64` |
| C + 32 | Manifest root reference: address `u64`, checksum `u128` |
| C + 56 | Free set reference, the same way |
| C + 80 | Client session table reference, the same way |
| C + 104 | Number of headers, `u32`, at most as many as fit before the checkpoint header |
| C + 108 | Zero, 4 bytes |
| C + 112 | The headers of the log installed with log view, 256 bytes each |
| after them | Zero, to the checkpoint header |
| 65,280 | The prepare header of the checkpoint op, 256 bytes, or zeros when no checkpoint names one |

The copies of one record differ only in the copy index and the checksum. How many headers VSR stores belongs to the VSR tasks; what a checkpoint writes into the record is in section 7. The checkpoint header is where a replica's log goes on from after a restart or a state sync (document 02 section 5); it took the last 256 bytes of the copy, which were zero, so a file written before it reads as one with no checkpoint header, and the version stays 2.

An update writes the whole record with the next sequence number to copy 0, 1, 2 and 3 in turn, and makes each copy durable (write, then fsync) before it writes the next. This is the quorum rule: at every instant the old record or the new one is on at least 2 copies, so a crash leaves one of them, never a mix. A sequence number other than the previous plus one is a bug and fails an assertion. Then the update reads the four copies back and writes again, in order, every copy that does not hold the new record at its own offset, until all four do. The update has finished, and the checkpoint is committed, only then. If the copies still need rewriting after 4 reads (`READ_BACKS_MAX`), the device keeps losing or misdirecting writes and the replica stops, as it does when a superblock write fails.

The read back is there for a misdirected write. A copy written at another copy's offset leaves its own offset with the old record and the other copy invalid, so only 2 copies may hold the new record. If the update finished there, a crash during the next update could leave no record on 2 copies. After the read back every finished update or open leaves 4 good copies, so a crash in the next update leaves a quorum. What 4 copies with a quorum of 2 cannot survive is a misdirected write and a torn write in the same update, before it finishes: they can leave one copy of each record and one invalid copy. Such a replica stops and repairs from its peers.

Open reads the four copies. A copy counts for its position only if its checksum holds and its copy index is its position, so a copy written at another copy's offset (a misdirected write) does not count; an unreadable copy does not count either. Open chooses the record with the highest sequence number held by at least 2 copies, then rewrites, in order, every copy that does not hold it, and reads back and rewrites as an update does. Opening checks, in this order, each failure with its own typed error and before anything is written: no copy with a valid checksum has another version (the version decides how the rest is laid out, so a file with a higher or lower version is refused), a record is held by 2 copies and no other record with its sequence number is, every format constant matches the binary's, the number of headers fits, the zero bytes are zero, and the cluster id, group id and replica index are the ones the replica was started with.

### WAL

- A prepare is header plus body. The header contains the checksum of the body, the checksum of the header itself, and the checksum of the previous prepare's header (hash chain).
- Slot index = op number mod slot count. A prepare is written to the prepare ring first, then its header to the header ring. The redundant header ring lets recovery tell a torn write (header ring has the old header, prepare slot is garbage) from corruption (header ring says the prepare should be valid).
- An append (`granite_storage::wal`) takes these I/Os, each submitted only after the previous one completed. A prepare of more than one sector first has its first sector, which holds its header, written and made durable with an fsync. The whole prepare is then written to its slot from the caller's buffer, without a copy, and made durable with an fsync. Its header then enters the in-memory copy of the header ring, whose sector holding it (16 headers) is written and made durable with an fsync. Only then is the append reported complete. So the header ring on disk never names a prepare that is not durable, and a write that tears over a slot always leaves the new prepare's header there if it leaves any of its sectors (recovery, below, depends on this). A prepare is written up to the end of its last sector, and the bytes after its body must be zero, so the slot content is a function of the prepare.
- Headers enter the in-memory header ring in op order: an op's header waits until every earlier op's prepare is durable. One header write is in flight at a time; it carries every header of its sector in the ring, and the sector of the oldest header not yet written goes first. So the header ring on disk always names a prefix of the appended ops, and appends complete in op order, as VRR §4.1 has a backup acknowledge. The first-sector write costs one more write and fsync per prepare of more than one sector; with `O_DSYNC` both of a prepare's fsyncs are redundant on Linux, which the phase-1 benchmarks decide.
- The append checks that the prepare's op follows the last one and that its parent is the last header's checksum; a prepare that breaks the chain is a bug in the caller and stops the process. A failed write or fsync stops the process too (decision 0003). At most the pipeline depth of appends are in flight; beyond that, and while a read of the slot is in flight, an append is refused and handed back, which is the caller's backpressure.
- A read by op is answered from the in-memory header ring: an op that a later op overwrote, or is overwriting, is not present, without any I/O. Otherwise the prepare slot is read and must hold a valid header with the checksum the ring holds for that op, and a body that matches it; each failure, and a failed read, is its own typed error, and the bytes are not returned.

#### WAL recovery

Recovery (`granite_storage::wal::recovery`) reads the header ring once, takes the head from it, then reads every prepare slot once, as far as the prepare the header ring names reaches or one sector, and classifies each slot. A prepare other than the named one is classified by its header alone. It fetches nothing: it reports what needs repair from peers (T2.2.4) and whether the head is uncertain (`recovering_head`, T2.2.5). A failed read counts as damage, of every entry for the header ring.

- A header ring entry is *zeros*, *valid* (a prepare header whose op maps to the slot, op 1 or later) or *damaged* (anything else, including a valid header of another slot, which is a misdirected write).
- A prepare slot is *zeros* (its header bytes are zero), *whole* (a valid prepare header that maps to the slot, and a body that matches it) or damaged, with or without a valid header that maps to the slot.
- The **head** is the highest op the header ring names, or 0 when it names none. Because the header ring on disk is a prefix of the appended ops, every op up to the head was appended, and each slot's op is the highest op up to the head that maps to it, if any.
- The head is **uncertain** when the header ring entry of the slot that the op after the head maps to is damaged: that op may have been appended and acknowledged. A damaged entry anywhere else cannot hide a later op, since the prefix would then include the op after the head. A corrupt slot below the head does not make the head uncertain (document 02 section 5).
- Every **corrupt** slot to which an op up to the head maps needs repair: that op, with its header checksum when the header ring still holds it, or when the slot holds that op's prepare whole (rows 3 to 5) and is not the slot of the op after the head, whose header then enters the recovered header ring, so that the log goes on naming the op; the hash chain gives the checksum otherwise. The slot stays corrupt, and a read of the op finds its prepare whole.

| Row | Header ring entry | Prepare slot | Class |
|---|---|---|---|
| 1 | zeros, and no op up to the head maps to the slot | zeros | missing |
| 2 | zeros, and no op up to the head maps to the slot | anything else | torn |
| 3 | zeros, and an op up to the head maps to the slot | anything | corrupt |
| 4 | damaged | anything | corrupt |
| 5 | valid, an older op than the slot's op | anything | corrupt |
| 6 | valid, the slot's op | that prepare whole (same header checksum) | clean |
| 7 | valid, the slot's op | a valid header of an op beyond the head, body whole or not | torn |
| 8 | valid, the slot's op | that op's header with a damaged body | corrupt |
| 9 | valid, the slot's op | damaged header | corrupt |
| 10 | valid, the slot's op | zeros | corrupt |
| 11 | valid, the slot's op | another valid prepare, of an op up to the head | corrupt |

*Missing* means nothing was ever appended to the slot. *Torn* means an append of an op beyond the head that a crash interrupted: it was never acknowledged, so it is discarded, and an assertion checks that a torn slot's op is beyond the head. *Corrupt* means the header ring names, or may name, a prepare that the slot does not hold whole: it may be committed and is repaired. Each row has a test in `crates/sim/tests/wal_recovery.rs` that writes that state to a simulated disk.

Why a crash alone never yields a corrupt slot: the header ring is a prefix (so rows 3 and 5 need a lost or misdirected header write), a header is written only over a durable prepare (rows 8 to 10 need damage or a lost write), and a torn overwrite leaves either the old prepare whole (row 6) or the new prepare's header (row 7, never row 8). Why damage alone never yields a torn slot: a slot is torn only when no op up to the head maps to it (row 2, a slot the log never completed an append to) or when it holds the header of an op beyond the head (row 7); damage cannot create a valid header, and the head and the header ring are what the log wrote. Seed gates in the same test file check both with 10,000 seeds.

Checked against Alagappan et al., "Protocol-Aware Recovery for Consensus-Based Storage", FAST 2018 (PAR; sections 2.3 and 3, see [02a](02a-replication-sources.md)). The header ring entry is PAR's persist record and identifier together: written after the entry, stored apart from it, checksummed and small enough to land whole (PAR §3.3.3, §3.3.4).

| Row | PAR |
|---|---|
| 1 | No counterpart: PAR's log is a preallocated file appended at its end, so an unused part is never read as an entry. |
| 2 | §3.3.3, ordered update: an entry without its persist record means a crash during the update, and the entry is discarded, which is safe because it was never acknowledged. |
| 3, 5 | No counterpart; see difference 4. |
| 4 | §3.3.3: a damaged persist record means corruption, not a crash. |
| 6 | §3.3.2: an item that matches its checksum is not faulty. |
| 7 | §3.3.3, ordered update: the newer entry has no persist record, so the crash case. |
| 8, 9, 10 | §3.3.3, ordered update: a mismatch while the persist record is present means corruption. |
| 11 | §3.3.4: the identifier, stored apart from the item, shows that the item is not the one recorded (a lost or misdirected write). |

Differences from PAR:

1. **Ordering.** PAR's log does not order an entry before its persist record (write both, then one fsync) and so cannot tell a crash from corruption for the last entry; it marks that entry corrupt and leaves it to the distributed protocol (PAR §3.3.3). We use the ordered update that PAR describes first, at the cost of an fsync between the prepare and its header, so no entry is ambiguous and the head is uncertain only when the header ring itself is damaged.
2. **A ring, overwritten in place.** PAR's log is appended; ours reuses slots. A torn overwrite that left the old header sector and some new body sectors would look exactly like a damaged old prepare. Writing the first sector first (WAL above) rules that state out; PAR has no counterpart.
3. **Later entries.** PAR also concludes corruption when the next entry or its persist record is present (§3.3.3). We do not look at later entries; the position of a slot's op against the head plays that role, and is exact because headers are written in op order.
4. **Lost and misdirected header writes** (rows 3 and 5). PAR counts lost and misdirected writes among the causes of corrupted data (§3.1, Table 2) and catches them by the checksum and the identifier kept apart (§3.3.4), but does not discuss a lost write of the persist record itself, which in its log would look like a crash. Here a header entry that should hold the slot's op, by the prefix, but is zeros or older can only be such a write, so the slot is corrupt. A lost write of the head's own header entry cannot be seen locally: recovery then takes the op before as the head and treats the acknowledged op as torn or absent. Replication covers it as it covers a lost replica, and the headers the superblock keeps with the log view (document 02 section 4) bound it; it stays a known limit of local recovery.
5. **Item and identifier both damaged.** PAR crashes the node (§3.3.4). We classify the slot corrupt and repair it: a slot's position and the head identify the op, so no identifier is needed to name it, except in the slot after the head, which makes the head uncertain instead.
6. **Snapshots and metadata.** PAR's renamed temporary files have no ambiguity (§3.3.3); ours are the grid and the superblock, whose 4 copies and quorum rule are above.

### Grid

- Blocks are addressed by a 64-bit index. A reference to a block is always (address, checksum). The checksum covers the block including its own address and type, so a misdirected write fails verification. A part block (type 5) carries its part's id and its index in the part instead of its address (section 4, Relocatable parts).
- Block I/O (`granite_storage::grid`): address 0 names no block; block `a` lies at offset `(a - 1) x 128 KiB` of the grid zone. A block starts with a 32-byte header, little-endian, and its content fills the rest:

  | Offset | Field |
  |---|---|
  | 0 | Checksum of bytes 16 to the end of the block, 128 bits |
  | 16 | The block's own address, `u64`; in a part block (type 5), the id of its part |
  | 24 | Block type, `u8`: 1 manifest, 2 free set, 3 client session table, 4 part header, 5 part block, every block of a part but its header (4 and 5 hold parts of the format of section 4; the minimal part trees wrote before T1.3.5 had the same types, and a reader refuses its header with a typed error, section 3, Flush) |
  | 25 | Zero, 7 bytes; in a part block, zero, 3 bytes, then at 28 the block's index in its part, `u32` |

  The layout is part of format version 2 (superblock) and needs no version bump: no file of that version held a block before it was defined. A write seals the header into the caller's buffer and writes the whole block from it. There is no read by address alone: a read takes the reference and the type it expects, reads the whole block into the caller's buffer with one device read, and checks it there, in this order, each failure its own typed error: the block matches its own checksum (bit rot, a torn write), that checksum is the reference's (a lost or misdirected write, a misdirected read), the address is the reference's, and the type is the expected one. A part block (type 5) has no address to check: its writer sets the part's id and the block's index (`grid::identify`), the grid seals them as they are with the type and the checksum, and a read checks the block's own checksum, the reference's and the type. For a part block, then, the reference's checksum is what catches a misdirected or lost write and a misdirected read. The (part id, index) is the part-level identity on top of it: the checksum covers it, so the checksum of a part block is unique to its part and its index, and a block of another part or of another index fails as `Mismatch`, even when its content is the same. A read does not compare the identity again: like the address check of the other types, which every other block type keeps, such a check could only fail where two checksums collide. The rest of the header layout is unchanged. The part block's identity was defined (T1.3.10) after files of format version 2 could hold part blocks, but before any file outside tests held one, so it changes the layout in place without a superblock bump, as the layouts below do: the same precedent as "no file of format version 2 held a block before it was defined". The bytes reach the caller only after every check; a failed read reports the reference it expected, which is what repair from peers (T2.2.6) requests. A chunk read (`Grid::read_chunk`, T1.3.8) reads only the sectors that hold a byte range of a block, at most the range rounded up to sectors and one sector more, and checks the range against a checksum the caller holds from another block the grid verified: a part's ordinal index entry (section 4, Partial block reads). It cannot check the block header, which it does not read, so a misdirected or lost write and a misdirected read are caught by that checksum alone; a failed chunk read returns no bytes either. The grid's table of operations in flight is sized when it is built; beyond it, or when the backend is full, a read or write is refused and handed back. A failed write stops the process (decision 0003). The grid does not fsync: a written block is durable only after a later fsync, which the checkpoint (section 7) issues before the superblock names the block.
- Free set (`granite_storage::free_set`): a bitset of allocated blocks, persisted at checkpoint. Blocks released during a checkpoint interval become reusable only after the next checkpoint is durable, so a crash can always fall back to the previous checkpoint.

  Allocation depends only on the calls made. An acquire takes the lowest free block outside every reservation. A reservation, made for compaction's worst case before it starts, is the range after the previous reservation's that holds the number of free blocks asked for; acquires against it take its lowest free block, so concurrent compactions get the same addresses on every replica whatever order their acquires come in. When every reservation has been forfeited, the next starts from the first block again. Acquire and reserve keep free the blocks the next checkpoint needs for the set's own encoding, and before the first checkpoint also those of the one after it, which takes its blocks before the first's are released; they return `no_space` rather than hand them out. Flushes and compactions reserve through the manifest, which also keeps free the most blocks its next checkpoint takes, `2 * ceil(P / 117)` for a manifest of at most P parts (section 3, Compaction of the log): so a checkpoint always finds room for its log, and the write that would have taken those blocks gets `no_space` instead. The bitset is sized for the group's limit at startup and nothing in the set allocates afterwards.

  At a checkpoint the set releases the blocks of the previous checkpoint's encoding, acquires those of the new one, and is frozen until the checkpoint is durable: the replica applies no op in between, so released blocks become free at the same op on every replica. It does this in steps of one block of each encoding (`FreeSet::checkpoint_step`), and frees the released blocks once the checkpoint is durable in steps of at most 1,000 bitset words (`FreeSet::durable_step`), visiting only the words that hold a released block, so no step grows with the grid. No reservation spans a checkpoint. The encoding is a chain of blocks of type 2, the superblock's free set reference naming the first; a grid of no blocks has no encoding and reference address 0. Each block's content, after the block header, little-endian:

  | Offset | Field |
  |---|---|
  | 0 | Grid size in blocks, `u64`, the same in every block of the chain |
  | 8 | Next block of the chain: address `u64`, checksum `u128`; address 0 on the last |
  | 32 | This block's share of the bitset, 16,376 `u64` words in order (fewer in the last block); bit `i` of word `w` is block `64 w + i + 1`, set if acquired |
  | after them | Zero, to the end of the block |

  Blocks released since the last checkpoint are written as free, and the chain's own blocks as acquired. Like the block header, the layout needs no version bump: no file of format version 2 held a free set block before it was defined. Recovery reads the chain from the superblock's reference, each block through the grid against the reference the previous one holds.
- Block cache: set-associative, fixed size, per shard, keyed by address, validated by checksum. An address maps to one set of 8 slots; a slot holds a block the grid verified and the checksum it was verified against, and a lookup hits only when both the address and the checksum match. An address is in at most one slot: caching it again overwrites the slot, and releasing the address empties it, so a released and reused address never returns its old content. Eviction is CLOCK within a set; a block enters unmarked and a hit marks it. All memory, the blocks and one 208-byte header per set, is allocated when the cache is built; a lookup, an insert and a release allocate nothing. It counts hits, misses and evictions and exports them with the hit rate (parts per million) as shard metrics.
- Grid repair (T2.2.6, `granite_vsr::replica`; the protocol is in document 02 section 5): a read that fails any of the checks above queues the block for repair and waits. The replica asks its peers for the block by (address, checksum), one at a time. It writes a peer's copy back only if it passes every check of a read against the reference, and then submits the read again; the write seals a part block's identity as the copy carries it, so the copy goes back byte for byte. If every other replica answers that it does not hold the block whole, the read fails with a typed error (`GridError::Unrepairable`) and returns no bytes, and the replica counts the block. A scrubber reads every block the state names, one every 10 ms, and repairs what fails, so damage that nothing reads is found within one cycle. At that pace a full scrub of a 1 TiB grid takes 23 h 18 min. The scrubber only reads and repair writes back exactly the bytes the reference names, so neither changes what the grid holds. All of this works because storage is byte-identical across the replicas of a group.

Checksums: 128-bit XXH3-128 (default secret, seed 0), computed only through `granite_base::checksum::checksum`. AEGIS-128L, what TigerBeetle uses, was the other candidate; the comparison and the reasons are in [decisions/0002](decisions/0002-checksum.md), which stays proposed until the x86-64 report confirms it. The choice is part of the on-disk and wire formats.

## 3. LSM forest

A shard holds one LSM tree per table, plus one per secondary index, plus internal trees (schema, session table, lock table, pending cross-shard transactions, derived-table state). A table with time segments holds one tree per time bucket instead (section 5). The set of trees is the forest; the manifest lists every part of every tree, and the time bucket each bucket's tree holds.

### Keys and ordering

- User table sort key: `(token, primary key)` for hash-partitioned tables, `(primary key)` for range-partitioned ones. `token` is the 64-bit hash of the partition key, so a tablet is a contiguous key range in the tree and all rows of one partition key are adjacent.
- `versioned` tables append `commit timestamp descending` to the sort key.
- Keys are encoded order-preserving into bytes for comparison in indexes; column data is stored typed.

### Memtable

- Row-oriented, sorted (skip list or B-tree over an arena), fixed capacity.
- Two memtables: mutable and immutable-being-flushed.
- Not durable by itself; rebuilt by replaying the WAL from the last checkpoint.

### Flush

`granite_lsm::tree`. A tree flushes at the beat, every compaction interval of ops (32), after the op's writes; never by time or by how full the memtable is. At the beat:

1. The flush the previous beat started has written its every block and the writes have completed. Its part joins level 0 of the manifest, with the timestamps of its rows' writes, and its memtable is emptied and becomes the spare.
2. Unless the mutable memtable is empty, it is frozen and the spare takes the writes. The free set reserves the most blocks the frozen memtable's part can take, by its rows and by its bytes: for its n rows and P bytes, the memtable's keys and rows (`Memtable::rows_size`) and 2 bytes of key length a row, the smaller of `Schema::blocks_within(1, n, P)` and one header block with `Schema::blocks_max(n)` blocks besides (section 4, Bounds of a part). An empty memtable makes no part.

Trees that share a free set, a shard's trees and its segments' trees, take the beat in two parts: every tree first installs its half's compactions and finishes its flush, each giving back its reservation (`Tree::beat_install`, section 3, Compaction), and only then does any tree freeze and reserve (`Tree::beat_reserve`). The free set takes a reservation's blocks from the lowest free ones after the previous reservation's, and goes back to its first block only once no reservation is left (section 2, Free set). If one tree reserved while another still held its reservation, the count would not reach zero until the checkpoint, and the cursor would move on by every reservation of a checkpoint interval: it would reach the grid's end and refuse with `NoSpace` while blocks before it are free, which the grid's growth, looking only at the free count, does not mend. In two parts the cursor goes back at every beat of an interval, and moves on by at most one interval's reservations: the flushes' and both halves' compactions'.

Between beats the flush runs in steps, which the shard thread runs as its slices allow (document 02 section 1). It writes the part with the stepped writer of section 4 (`granite_columnar::writer`), reading the frozen memtable once for the keys and once per group, with no row buffer: a step takes rows into the open chunk until it is full and encodes it, or ends a pass, or hands out one block to write, the data blocks as they fill and then the key index, ordinal index and filter blocks and the header. So a step handles at most one chunk's rows or one block; a filter block visits the hashes of its own keys and of the two buckets of hashes at its ends, which the writer links as it takes the keys. The steps take the reservation's blocks lowest first and the next beat gives back the rest, so the blocks written and their addresses depend only on the ops, not on when the steps ran, and every replica writes the same bytes at the same addresses. The shard runs any step still left before the beat, which is backpressure on the commit path. Writes go on into the mutable memtable during the flush, and reads find the frozen memtable's rows in it until its part joins the manifest. A write the mutable memtable has no room for is refused with a typed error; the memtable's capacity must cover the writes of one interval.

The checkpoint (section 7) holds every row up to its op: at the checkpoint op, the shard runs the flush the beat started to its end and finishes it before step 1, so no reservation spans the checkpoint. Recovery rebuilds the memtables by replaying the ops after the checkpoint; a flush cut short by a crash leaves blocks that the recovered free set holds as free.

A tree's rows are of its table's part schema (section 4): `_ts` first, then the table's columns, in the groups of its layout. A write gives a row's table columns in the row encoding of document 03 section 2.4, and the tree puts the op's timestamp before them as `_ts`. A flush and a compaction (Compaction, below) write parts of the format of section 4, a part's blocks bound to its id (section 4, Relocatable parts; `granite_lsm::part::relocate` rewrites its header for other addresses). The part's id is the low 64 bits of the checksum of (tree `u32`, op `u64`, level `u8`, ordinal `u32`), little-endian: the op of the beat that started the flush, level 0 and ordinal 0; or the op at which the compaction started, its output level and the output part's ordinal from 0 (`granite_lsm::part::id`).

A tree's parts hold at most `rows_max` rows, which may not pass `rows_limit(schema)`, the most rows n whose part fits its header, `Schema::blocks_max(n)` at most 4,516 (section 4): so writing a part is never refused.

Before T1.3.5 the flush and compaction wrote a minimal part instead: its rows packed into data blocks and a header block listing them (its row count `u64`, its data block count `u32`, four zero bytes, then each data block's address and checksum), of the same block types 4 and 5. A reader of this format refuses its header with a typed error, `Version` or `Corrupt`, never reading it as a part, and a compaction takes a part of fewer blocks than version 5 needs as its input, to refuse it so when it reads the header; a test checks it for row counts whose low bytes read as version 5, and `granite inspect` reports each part of a file of minimal parts as a header that does not decode. No file outside tests held a minimal part, so the change needs no superblock format bump.

### Levels

- Level 0: parts flushed from the memtable, may overlap; it is kept at 1 part.
- Levels 1 to 6: non-overlapping parts, each level 8x the previous (growth factor to benchmark): level N is kept at 8^N parts.
- Levelled compaction: a part from level N is merged with the overlapping parts in level N+1 (Compaction, below).

### Compaction

`granite_lsm::compaction`, driven by `granite_lsm::tree`. A compaction merges one part of level N with every part of level N+1 that overlaps it, and writes the result as new parts of level N+1. On equal keys the row of level N wins, since it is newer. An input's rows outside its manifest key range are dropped, so a clipped part (section 4, Relocatable parts) leaves only its visible rows; once a row is past the range, the rest of that part's blocks are not read, and all its blocks are released as usual. Output parts are cut at a fixed number of rows per tree, `rows_max`. A flushed part has at most `rows_max` rows too, because the memtable refuses a new key beyond that with the same typed error as when its arena is full. So a compaction of k + 1 inputs writes at most k + 1 parts.

**Which part.** Each level has a target: 1 part for level 0, 8^N parts for level N. A compaction starts out of a level only when the level holds more parts than its target. From level 0 it takes the oldest part (the largest timestamp maximum comes first, so the last part). From a deeper level it takes the part that overlaps the fewest parts of the next level, and the first in key order when several tie. The choice reads only the manifest.

**When.** Each compaction interval (32 ops) is split into two halves:

- The first half compacts out of levels 0, 2 and 4.
- The second half compacts out of levels 1, 3 and 5.

So no level is read by one compaction while another writes it. At the start of a half, after the beat (section 3, Flush), the tree starts a compaction out of each such level that is over its target, in level order. Each compaction reserves its blocks in the free set before it starts, in that same order:

- for its i inputs, from the manifest alone, the smaller of the outputs' blocks by their rows, i (1 + `Schema::blocks_max(rows_max)`), and by their bytes, `Schema::blocks_within(i, i rows_max, P)` (section 4, Bounds of a part): no more output parts than inputs, each of at most `rows_max` rows. P is the inputs' data bytes and i rows_max times the schema's width. An output row's key, its key length and its String and Bytes contents are stored raw, so an input's data blocks hold them, and those are at most its blocks less its header, key index, ordinal index and filter blocks, at least one of each: (size / 131,072 - 4) blocks of 131,040 bytes. The rest of a row's plain size is at most the width, whatever the inputs' codecs: a merge can encode worse than its inputs, as two constant columns interleaved do. By rows alone a compaction out of level 0 could reserve 10 × 4,517 blocks, about 5.5 GiB, for parts of any size.

**Passes.** A compaction writes each output part in the writer's passes (section 3, Flush), reading its inputs a chunk at a time into buffers sized when the tree is built. The key pass merges the inputs' key chunks, the upper level winning on equal keys, drops an input's rows outside its manifest key range, and stops the output at `rows_max` rows; it records the merge as one byte per row met, which side it came from, whether it is kept, and whether its side moves on to its next part. Each group's pass then follows that record through the inputs' chunks of the group, from where the pass before it stopped. The record holds at most `inputs_max * (rows_max + 1)` bytes and the reader keeps every input's header, both sized at construction, so no step allocates.

The beat at the end of the half installs each compaction. One manifest change removes the inputs and adds the outputs. The inputs' blocks are released (free once the next checkpoint is durable, section 2), and the rest of the reservation is given back. If the manifest lacks room for the outputs, the beat is refused with a typed error and changes nothing. A refused beat is not taken again at the same op: the next interval's beat takes what was left. At a checkpoint op the half's compactions start after the checkpoint is durable, so no reservation spans a checkpoint.

**Pacing.** Between the start and the end of a half, the compaction runs in steps. A step reads one block, loads one input chunk, takes rows into the open output chunk and encodes it or ends a pass, or writes one block, so it handles at most one chunk's rows or one block. After every op the shard runs a fixed quota of steps for each tree. There is no timer and no load feedback. The steps take a reservation's blocks lowest first, so every replica writes the same bytes at the same addresses, however its steps fall. The quota is the most steps the compactions of one half can take, divided by the half's 16 ops. A step that is still left at the end of the half runs before the beat, which is backpressure on the commit path.

**Parts that break the format.** A compaction reads its inputs as the scan does (section 4, Reading), and refuses with a typed error a part that breaks the format, never writing a row it misread. It also refuses, when it reads an input's header, a header that names a block outside the grid or one the free set does not hold: the install releases every block a header names, and the compaction never reads the filter and key index blocks. A block named twice stops the process at its release, before any damage; the block of another live part is not caught. After such an error the compaction cannot go on, and the beat at the end of its half cannot install it: the shard stops the replica, as after a failed write.

**Bounds.** Let G_N be the target of level N.

- Level N ≥ 1 never holds more than G_N + 1 parts.
  - Between two starts of the compaction out of level N, one compaction into it is installed. That compaction removes k parts of level N and adds at most k + 1, so the level gains at most 1 part.
  - The compaction out of level N removes 1 part whenever the level is over its target.
- Level 0 never holds more than G_0 + 2 = 3 parts. It gains one flushed part per interval, and two in the interval of a checkpoint, whose flush lands at the same op as the beat's.
- A compaction out of level 0 takes at most 1 + (G_1 + 1) = 10 parts.
- A compaction out of a level N ≥ 1 takes at most 9 parts.
  - In two levels of disjoint parts, the overlapping pairs number at most the parts of both levels minus 1.
  - Out of n > G_N parts, the part with the fewest overlaps therefore overlaps at most (n + 8 G_N) / n < 9 parts of the next level.
- A compaction of i inputs takes at most i (3 + 4 C + 7 G + B) steps (`compaction::steps_max`), where each input and output part holds at most C = `Schema::chunks_max(rows_max)` chunks and B = `Schema::blocks_max(rows_max)` blocks besides its header, and G is the schema's groups:
  - reads: a header per input, and for each chunk loaded at most an ordinal index block and a data block;
  - loads: each input chunk once in its sequence's pass, and at each output part's group passes each side's chunk where the last pass stopped again: at most i C + 2 i G;
  - encodes: at most C chunks per output part, and G + 1 ends of a pass;
  - writes: B + 1 blocks per output part, at most i parts.

  The quota covers the larger half:
  - first half: (10 + 9 + 9)(3 + 4 C + 7 G + B) steps;
  - quota: 28 (3 + 4 C + 7 G + B) / 16 steps per op, rounded up.

  An assertion checks every step against this bound.
- The last level, 6, has no compaction out of it. It holds the tree's data, at most 8^6 + 1 parts. A tree whose data needs more parts there fails the assertion that a compaction out of level 5 takes at most 9 parts.

`bench/results/t1-2-4-compaction.md` gives the full argument and the measurements.

### Manifest

`granite_lsm::manifest`. For every tree, the parts of each level 0 to 6, each with its key range, timestamp range, size in bytes and the (address, checksum) of its header block. The key range is the part's visible range: the rows of the part that exist for every reader. A part this shard writes has its first and last key as its range; a part installed clipped by a move (document 04 section 2) has a narrower range, and its rows outside it are invisible (section 4, Relocatable parts). The overlap rule and the lookups below use the entry's range, never the rows. The timestamp range stays that of all the part's rows, so it may be wider than the visible rows': it only selects which parts a reader opens, and a wider range opens a part that holds nothing in time, never misses one. A part is named by (tree, level, header reference). Level 0 may overlap; in levels 1 to 6 an assertion rejects a part whose key range meets another's, touching bounds included. A key lookup returns the parts that may hold the key newest first: level 0 by descending timestamp maximum, then level by level, inspecting every level-0 part and at most one part of each deeper level. A range lookup returns the overlapping parts in the same order, by key within a level. The manifest holds at most a number of parts fixed when it is built, and refuses one more with a typed error. A key bound is at most 528 bytes, the largest primary key between a 64-bit token and a 64-bit timestamp (secondary index keys are not yet bounded).

The manifest also holds the time buckets of segmented tables (section 5, `granite_lsm::manifest::Bucket`): for each (table, bucket), the tree that holds the bucket's rows. The first row written to a bucket creates it, at that op, and gives it the next tree id from 2^31 up (a table's own tree, and every tree that is not a bucket's, is below 2^31). The id is never given to another bucket, and a bucket keeps it while its tree is released and reopened. A bucket counts as an entry towards the manifest's limit, as a part does, and the limit's refusal is the same typed error. The buckets are kept as an array of 16 bytes each (table `u32`, bucket `u64`, tree `u32`), sorted by (table, bucket), with at most as much again of spare room. Finding a bucket's tree, or the buckets of a table within a range of buckets, is a binary search: at most `2 * (ceil(log2(n + 1)) + 1)` buckets compared for n buckets, 30 at 10,000, whatever the range holds. Buckets are not removed yet (T7.2.5 drops them).

Persistence is a log of changes in grid blocks of type 1. Changes wait in memory until the checkpoint as differences against it: a part added and removed in one interval leaves nothing. At the checkpoint (section 7, step 1, before the free set is encoded) the manifest checks that the free set has room for the most blocks the checkpoint can take, or refuses and changes nothing (every reservation leaves that room, section 2, so the refusal is only a check), then fills blocks one at a time, taking each from the free set as it fills it, with the buckets created since the last checkpoint in the order of (table, bucket) and then the changes in the order of (tree, level, header reference), or, on a rewrite, with every bucket and then every live part in lookup order (tree, level, place in the level), and each block references the one written before it; the superblock's manifest reference names the newest, address 0 for an empty log. Recovery reads the log from the newest block to the oldest, the newest entry of each part deciding, and yields the manifest only once the oldest block is read: a block that fails verification is requested from peers by its reference and nothing of the log is applied before it is read.

Compaction of the log: let B be the most blocks the live parts and the buckets can take written once, and C the most the changes and the new buckets can: the smaller of the entries divided by 117, rounded up, and of the bytes over the least a full block holds (every block but the last holds more than its space less the largest entry). The manifest keeps the parts, the changes and their bytes counted as they change, so B and C cost nothing to find. When the log's blocks plus C would pass 2B, the checkpoint writes the live parts instead, as a new log of at most B blocks, and releases the old log's blocks (free after the checkpoint is durable, so the previous checkpoint's log survives a crash). A block holds at least 117 entries of the largest size, so after every checkpoint the log is at most `2 * ceil(L / 117)` blocks for L live parts and buckets, and writing it costs amortised O(1) blocks per change.

Each block's content, after the block header, little-endian, every unused byte zero:

| Offset | Field |
|---|---|
| 0 | The block before in the log: address `u64`, checksum `u128`; address 0 on the oldest |
| 24 | Entries, `u32` |
| 28 | Zero, 4 bytes |
| 32 | The entries, each: change `u8` (1 add, 2 remove), level `u8`, tree `u32`, key-min length `u16`, key-max length `u16`, timestamp min, timestamp max, size, header address (`u64` each), header checksum `u128`, then key min and key max; or for a bucket: change `u8` (3 bucket), table `u32`, bucket `u64`, tree `u32`, 17 bytes |

Like the block header, the layout needs no version bump: no file of format version 2 held a manifest block before it was defined. The bucket entry (T6.1.5) was added the same way, before any file outside tests held a manifest block; a log without buckets reads as before, and a reader without the entry refuses it with the typed error of an unknown change. Recovery takes a bucket from any entry of the log; one bucket in two trees, one tree for two buckets, a tree id below 2^31 or a table id at or above it is malformed.

### Deterministic pacing

Compaction is driven by op number, not by time or load. Every committed op grants a fixed quota of compaction work, and flushes happen at fixed op intervals. Checkpoints happen every fixed number of ops. Two replicas that have committed the same ops have performed the same compaction steps and allocated the same blocks. This is what makes the grid byte-identical.

Consequence: compaction must be provisioned for the worst case, and it cannot fall behind. If the quota cannot be met by the disk, commit latency rises; that is backpressure by design.

The quota and the half intervals are in "Compaction" above.

## 4. Part format

A part is an immutable run of rows sorted by the sort key, stored in PAX layout.

```
part
 ├─ part header block: schema version, row count, key range, timestamp range,
 │                     level, per-column stats, references to the blocks below
 ├─ filter blocks:     blocked bloom filter over primary keys
 ├─ key index blocks:  sparse: first key of each key chunk; the chunk's
 │                     ordinal index entry gives its first row ordinal
 ├─ ordinal index blocks: per key chunk and per chunk of each column group:
 │                     first ordinal -> (block, offset, length, chunk checksum)
 ├─ skip-index blocks: per chunk min/max per column; optional bloom/set
 └─ data blocks:       encoded chunks, several per block, packed in order
```

Version 5 of the format (T1.3.2, T1.3.10, T1.3.3, then T1.3.4) has the header, key index, ordinal index, filter and data blocks, with the lightweight codecs inside the chunks of column groups and nullable, String and Bytes columns among them; skip indexes (T6.1.3) come later. Its field-by-field layout is under Format, version 5, below, and the filter's under Primary-key filter, version 1.

### Column groups and layout (revised 2026-11-17)

Review finding: with 20 to 100 columns per row and point reads of any age, one block per column makes a whole-row read from a deep level cost up to 100 block reads. Column groups are therefore the central concept, not an option.

- **Column group:** a set of columns stored together. Within a group's chunk each column is still encoded separately and contiguously (true PAX), so one read fetches every column of the group and decoding stays vectorisable.
- **Layout** is declared per table, with no default (the schema is rejected without it):
  - `row`: one group holding all columns. A point read of a whole row is one chunk read per level hit. Scans read all columns from disk but still decode only what they need.
  - `columnar`: one group per column. Best scans and compression; a point read costs one chunk read per requested column, issued in parallel.
  - `groups(...)`: explicit groups, for example a hot group of five columns read by transactions and a cold group for the rest.
- **Chunk:** one group's values for a run of consecutive rows, independently decodable. Each group has its own chunk size, set by a byte target rather than a row count: about 32 KiB for multi-column groups (so a point read fetches 32 KiB, not megabytes), up to 8192 rows for single-column groups.
- **Addressing:** rows in a part are numbered by ordinal. The key index maps a key to an ordinal; each group has an ordinal index mapping to (block, offset, length, chunk checksum).
- **Partial block reads (T1.3.8, `granite_columnar::read`):** because the index entry carries the chunk's own checksum, a point read fetches only the sector-aligned byte range of the chunk, not the whole 128 KiB block: one device read of at most the chunk's length rounded up to sectors and one sector more. Block-level checksums remain for scrubbing and repair. A chunk whose sectors fail to read or fail their checksum is read again as the whole block, which the grid checks against its reference. If the block passes, the chunk is taken from it, checked against its entry again; if the block fails too, the read returns `Error::Repair` naming the block's reference, for repair from peers (T2.2.6), and no bytes. A sound block whose chunk does not match its entry was written so, and the read returns `Error::Checksum`. So no byte reaches a decoder unchecked against the chunk's checksum.
- **Columnar projection (phase 6, optional):** a `row` table may additionally keep a columnar copy of selected columns in its deepest levels, for tables that need both whole-row reads of any age and fast scans. It costs space and compaction work, so it is opt-in.

Expected device reads for a point read that misses the row cache, per level that passes the filter, with filter blocks, key index blocks and the part's key chunk in the block cache: `row` layout 1; `columnar` or `groups` one per requested group, all submitted in one batch. A key chunk is in a data block read through the block cache like any other block (section 2, Grid), not a block of its own kind; when it is not cached, the read costs one device read more, before that batch, to find the row's ordinal. Caching every part's key chunks takes the keys themselves, about 18 bytes a row for a 16-byte key (the key and its 2-byte length), against the filter's 10 bits a row, so a large tree keeps only its hot key chunks cached. The latency report of T1.3.5 gives the case of an uncached key chunk apart from the cold and warm runs, which decides whether `row` parts should later keep each row's key next to it.

- **Relocatable parts (added 2026-11-18, rules by T1.3.10):** a part can be installed at different addresses in another group's grid during a tablet move (document 04 section 2) by rewriting only its header. The rules, kept by the format below (and by the minimal part trees wrote before it, section 3, Flush):
  - Blocks inside a part refer to each other by their index within the part, never by grid address. Only the header block holds grid addresses: its list of references, from index to (address, checksum), is the part's extent map. No other block holds an address, and the block types keep it so: a part block's grid header has the part's identity where other types have their address (section 2, Grid), and the encoders of the other blocks take no reference.
  - Each block but the header is a part block (type 5) that identifies itself by (part id, index): the grid header holds both, and the block's checksum covers them. So its bytes and its checksum do not depend on its address. Moving the part copies them unchanged and rewrites only the header with the new addresses and the same checksums. A block of another part, even with the same index and content, has another checksum and fails its reference (section 2, Grid).
  - The part id is a deterministic function of what wrote the part (section 3, Flush): the same on every replica and unique among the parts of the grid that wrote them. A part keeps its id when it moves, so after a move two parts that came from different groups can share an id. Their blocks still differ by checksum, unless their contents are the same too, and then the bytes are the same and reading either is reading the other. The move protocol (T4.4.3) must not rely on part ids being unique across grids.
  - The header block stays address-bound (type 4): it is the block a move rewrites, and its new reference goes into the target's manifest.
  - A manifest entry's key range is the part's visible range (section 3, Manifest). A move may install a part clipped, with a range narrower than its rows; the rows outside it are invisible. Scans and point reads skip them, and a compaction drops them, so the part's next rewrite holds only its visible rows (section 3, Compaction).

  How the rules keep the byte-identity invariant (section 3, Deterministic pacing). Within a group, every replica writes a part's blocks with the same identity, the same content, at the same addresses, so its grid is unchanged. In a move, the source's blocks reach every target replica byte for byte, at addresses the target's log reserves, so they are the same on every target replica. Each block is checked by its checksum alone, which does not depend on the address, so it does not matter which source replica or in what order the blocks come. The rewritten header is a function of the original header and those addresses, and the visible range comes from the log, so the header and the manifest entry are the same on every target replica too. The compaction that drops the invisible rows is deterministic like any other. The source's grid and the target's differ, as two groups' grids always do.

- **Hidden columns:** `_ts` (commit timestamp, u64) on every table; `_tombstone` (bool) on versioned tables.
- **Nullable columns:** a validity chunk next to the value chunk (Nullable and variable-length column chunks, below).
- **Variable-length columns:** an offsets chunk plus a bytes chunk (the same).

### Format, version 5

`granite_columnar::part`. A part is written from rows in strictly ascending key order, each a key of at most 528 bytes (section 3, Manifest) and its values in the row encoding of document 03 section 2.4 with `_ts` in front: every column in order, then the heap of the String and Bytes values. Column 0 is `_ts`, a `u64`; the table's columns follow in declaration order (document 03 section 1). Each column has a type: a fixed width in bytes, at least 1, which holds every fixed-width type of document 03 section 2.2 as its storage representation; Bytes(max) or String(max), a value of at most `max` bytes; and either may be Nullable. In the row a column takes its width, a String or Bytes column a slot of 8 bytes (the value's offset in the heap and its length, `u32` each), after a flag byte if Nullable. The largest row, `_ts` and every String and Bytes value at its maximum included, plus 1 plus the codec ids of all columns (one per column, two for a Nullable one), may be at most 65,536 bytes, so that a chunk of one row, its header included, stays within twice the 32 KiB target. A part has 1 to 1,025 columns: the table's at most 1,024 and `_ts`. Its groups follow the table's layout: `row` is one group of every column, `_ts` first; `columnar` is one group per column, `_ts` the first; `groups(...)` is the declared groups in order, `_ts` added at the head of the first. The codecs of the deeper levels (T6.1.1) are not in version 5.

The writer refuses rows, with a typed error and no part, that hold a String or Bytes value longer than its maximum or a String value that is not UTF-8 (Nullable and variable-length column chunks, below). It ignores the bytes of a null's slot and any heap bytes no slot names; the reader gives the rows back with the heap in column order, each slot's offset the heap's length before its value, and a null's flag and slot zero.

A part's row adds `_ts` and a group chunk's header to a table's row, so the row limit of document 03 section 8 counts them: `Table::validate` refuses a table whose largest row, with `_ts`, 1 and the codec ids, passes 64 KiB, and every table the schema admits fits a part. The part keeps its own check of the bound: a part schema built against it fails an assertion, and a header that breaks it is refused with a typed error.

The rows are cut into chunks, numbered by row ordinal from 0:

- Key chunks: the keys, each a length (`u16`) and its bytes, in order; a chunk takes keys while it stays within 32 KiB, and always at least one.
- Group chunks: for each group, a run of consecutive rows. A row's plain size in a group is the width its columns take in the row plus the lengths of its String and Bytes values; a chunk's header is its version byte and the codec ids of the group's columns. A chunk of a group of one column takes rows while they are at most 8,192 and their plain sizes with the header fit a block (131,040 bytes); one of a group of several takes rows while their plain sizes stay within 32 KiB. Each takes at least one row, and the last takes the rows left. A chunk is never longer than its rows' plain sizes with its header, so a chunk of a group of several columns is at most 64 KiB, and a chunk of a group of one column fits a block. For a group of fixed-width columns this is 8,192 rows, or fewer if they would not fit a block with the header, and 32 KiB divided by the row width, at least 1, as version 3 had it. A group chunk is a header version byte, 1, and then the group's columns in the group's order. Each column is a column chunk of its values for the chunk's rows: for a fixed-width column that is not Nullable, the values, each as document 03 section 2.2 stores it, encoded as Lightweight codecs, version 1, below gives: a codec id, the codec's parameters, then the data; for a Nullable, String or Bytes column, the column chunks of Nullable and variable-length column chunks, below. The codec ids and their parameters are the chunk header, one part of it per column, after the version byte. A reader reaches a column by reading the version and each earlier column's ids and parameters, and the last offset of each earlier String or Bytes column, and skips the data, the dictionary entries and the contents by their sizes, which the parameters, the last offsets and the chunk's rows give. So reading one value touches a number of bytes that depends on the group's columns, never on the chunk's rows.

The part's blocks besides its header are numbered from 0, in this order. Every block is a grid block of the part's type (section 2, Grid): the header block type 4, all others type 5, part blocks whose identity is the part's id and the block's number (Relocatable parts, above). Every field is little-endian and every unused byte is zero.

1. **Data blocks.** Every chunk in order, the key chunks first and then each group's chunks in group order, packed one after another from the start of a block; a chunk never spans two blocks, and one that does not fit the rest of a block starts the next. A block may hold chunks of several groups.
2. **Key index blocks.** The first key of each key chunk, in order. A block holds an entry count (`u32`), at least 1, then the entries, each a key length (`u16`) and the key; an entry that does not fit starts the next block.
3. **Ordinal index blocks.** One entry of 40 bytes per chunk, in the order of the data blocks: the key chunks, then each group's. Entry k is at byte 40 (k mod 3,276) of block k div 3,276 of the ordinal index.

   | Offset | Field |
   |---|---|
   | 0 | First row ordinal of the chunk, `u64` |
   | 8 | Rows in the chunk, `u32`, at least 1 |
   | 12 | The data block holding the chunk, `u32` |
   | 16 | Offset of the chunk in the block's content, `u32` |
   | 20 | Length of the chunk, `u32`, at least 1 |
   | 24 | Checksum of the chunk's bytes, `u128` |

4. **Filter blocks.** The lines of the part's primary-key filter (Primary-key filter, version 1, below), as many blocks as its lines need: line j is at byte 32 + 64 (j mod 2,047) of filter block j div 2,047. The first 32 bytes of a filter block's content are zero, so that with the 32-byte grid header every line starts at a multiple of 64 bytes from the block's start and is one cache line of a block read into a buffer aligned to 64 bytes.

The header block, which the manifest names. A part has at most 4,516 blocks besides it, as many references as the largest header has room for.

| Offset | Field |
|---|---|
| 0 | Format version, `u16`: 5 |
| 2 | Level the part was written for, `u8`, 0 to 6 |
| 3 | Zero, 1 byte |
| 4 | Columns C, `u16`, 1 to 1,025 |
| 6 | Groups G, `u16`, 1 to C |
| 8 | Schema version the part was written with, `u64` |
| 16 | Rows, `u64`, at least 1 |
| 24 | Smallest `_ts`, `u64` |
| 32 | Largest `_ts`, `u64` |
| 40 | Data blocks, `u32`, at least 1 |
| 44 | Key index blocks, `u32`, at least 1 |
| 48 | Ordinal index blocks, `u32`: the entries divided by 3,276, rounded up |
| 52 | Key chunks, `u32`, at least 1 |
| 56 | Length of the first key, `u16` |
| 58 | Length of the last key, `u16` |
| 60 | Filter blocks, `u32`: the filter's lines divided by 2,047, rounded up |
| 64 | The first key, then the last |
| then | C columns in order, each: its kind, `u8` (0 a fixed width, 1 Bytes, 2 String, plus 128 if Nullable); its size, `u32` (the width in bytes, 1 to 65,535, or the maximum length); then its statistic: the bytes of its column chunks in the part's chunks, codec ids, parameters and contents included, `u64` |
| then | G groups in order, each: its column count `u16`, its chunk count `u32` (at least 1), its columns (`u16` each) in the order stored |
| then | The extent map: the references of blocks 0 on, each: address `u64`, checksum `u128` |

Every column is in exactly one group, and the columns' types obey the row bound above. The format version comes first so that a reader refuses a part of a version it does not know before it reads anything else.

Reading. A reader is given the header block's content and the contents of the blocks it names, verified by the grid against their references, and still trusts nothing in them: every count, offset and length is checked before it is used, every chunk against the checksum of its entry before it is decoded, a column's kind must be known, a group chunk's version byte must be 1 and its column chunks must fill it exactly, the header's rows times a group's row width (the widths its columns take in a row) may not exceed that group's chunks times 131,040 bytes, the chunks, each at least its version byte and the least of each column chunk (an id and one value; 4 bytes of offset for a String or Bytes column; 2 bytes more for a validity chunk), must fit the data blocks, and a chunk's rows times its group's width may not exceed 131,040 bytes, so that no chunk decodes to more than a block's content and the contents it holds, and a part that breaks a rule the reader relies on is refused with a typed error, never a panic. The rules that only the writer keeps (where chunks are cut and packed, which codec the rule picks, and the zero bytes outside the header and in the last byte of packed data) are not checked by the reader; the block checksums cover them. A scan, a compaction and a point read also refuse a header of another manifest size or schema than the tree's, or of more rows than the tree's parts hold or more chunks than those rows take; a scan and a compaction refuse a key not above the one before it in its part and, walking a sequence, an entry that does not start where the one before it ends, or at row 0; a scan and a point read refuse a chunk entered through the key index, past the part's first chunk, whose first key is above the key sought. Reading the whole part also checks that the chunks of each sequence follow each other from ordinal 0 to the part's rows, that the keys ascend and the key index matches the key chunks, that the filter passes every key, and that the header's key range, timestamp range and statistics are those of the rows. A chunk is decoded from its entry, its block's bytes and the header's schema alone, so a chunk is read without reading any other.

Schema changes. The header records the schema version and the columns the part was written with. After a column is added (document 03 section 1), a part written before it is read with the new column taking its default in every row, between the row's columns and its heap; the columns are matched by position, so a part's columns are a prefix of the table's. The reader takes only fixed-width defaults so far: a String or Bytes column added later needs its default's contents put in each row's heap, which is not done yet.

Writing the same rows with the same schema and level gives the same bytes, and the same blocks give the same references once written with the same part id; only the header's reference depends on the addresses. Rows that would need more than 4,516 blocks are refused with a typed error. The writer runs in steps (`granite_columnar::writer`), each encoding at most one chunk or handing out one block, and `part::write` is a loop over it, so the flush, the compaction and `part::write` share one encoder (section 3, Flush). Since T1.3.5 the tree writes and reads parts of this format, with no change to its layout.

Bounds of a part. A part's writer and its readers size their buffers, and the tree its reservations and steps, by the most chunks and blocks a part of n rows of a schema can take (`granite_columnar::part::Schema`). With `cut(n, l) = floor((n - 1) / l) + 1`, the runs of at least l items that n items take, and `least(limit, m) = floor((limit - m) / m) + 1`, the fewest items of at most m bytes in a run cut once the next item would pass `limit` bytes:

- Key chunks: `cut(n, least(32,768, 2 + 528))`, each key chunk but the last holding more than the target less one key entry (`Schema::key_chunks_max`).
- A group's chunks, for m the most bytes a row of the group takes in its chunk's plain size (each column's width and longest value) and h its chunk's header (the version and its columns' codec ids): `cut(n, min(8,192, least(131,040 - h, m)))` for a group of one column, `cut(n, least(32,768, m))` for a group of several. C is the key chunks and every group's (`Schema::chunks_max`).
- A chunk is at most `min(131,040, h + 8,192 m)` bytes for a group of one column, `h + max(32,768, m)` for one of several, and 32,768 for a key chunk; a reader refuses a longer one with a typed error (`Schema::chunk_max`).
- Blocks besides the header: a data block per chunk at most, since a data block is closed only when the next chunk does not fit; the key index blocks of the most key chunks, `cut(key chunks, least(131,036, 2 + 528))`; the ordinal index blocks, `ceil(C / 3,276)`; and the filter blocks, `ceil(lines(n) / 2,047)`. In all, B = `Schema::blocks_max(n)`, at most 4,516 for a part the tree writes (section 3, Flush), against the 5,459 data blocks of the minimal part's header.

Blocks within a byte bound. Parts that hold R rows in all, p parts at most, whose plain bytes are at most P (for each row its key and the key's 2-byte length, the schema's width and its String and Bytes contents), take at most `Schema::blocks_within(p, R, P)` blocks, headers included. A chunk that is not its sequence's last in its part is cut either at 8,192 rows (a group of one column) or because the next row would pass its limit L_s: 32,768 for the key chunks and a group of several columns, 131,040 - h for a group of one. That row is in the next chunk, so the two hold more than L_s, and each chunk is in at most two such pairs:

- Chunks: at most C' = 2 P / L + s R / 8,192 + (1 + G) p, for L the least limit, s the groups of one column and G the groups; the key chunks alone at most 2 P / 32,768 + p.
- Encoded bytes: a chunk encodes to at most its header and its plain bytes, the codec being the shortest and plain among them, so E = P + C' h for h the largest header.
- Data blocks: a data block that is not its part's last and the chunk that did not fit hold more than 131,040 bytes, so at most 2 E / 131,040 + p, and at most C'.
- Key index blocks: the key chunks / `least(131,036, 2 + 528)` + p; ordinal index blocks: C' / 3,276 + p; filter blocks: (`lines(R)` + p) / 2,047 + p; and p headers.

The bound relies on keys and String and Bytes contents being stored raw, and on a column added later taking only a fixed-width default (section 4, Schema changes). A codec for contents, or a String default, must revisit it. A limit stays: a flush or compaction whose real data needs more blocks than the free set has after its cursor is refused with `NoSpace` even while the grid could still grow, since the grid grows one step only when fewer than 1,024 blocks are free outside reservations (`FreeSet::growth`). Nothing sets a production `rows_max` yet.

Version 2 replaced version 1 before any part was written into a tree (the flush and compaction then wrote the minimal part of section 3), so a reader refuses version 1 with the same typed error as any version it does not know. Version 3 (T1.3.10) replaced version 2 the same way: its fields are those of version 2, but its blocks after the header are bound to the part's id and their number instead of their address, so a reader refuses version 2 with the same typed error. Version 4 (T1.3.3) replaced version 3 the same way: it adds a kind and a 4-byte size to each column of the header in place of its 2-byte width, which takes the most blocks of a part from 4,644 to 4,516, and the column chunks of Nullable, String and Bytes columns; a reader refuses version 3 with the same typed error. Version 5 (T1.3.4) replaced version 4 the same way: it adds the filter blocks after the ordinal index, and their count in the header's 4 zero bytes at offset 60; a reader refuses version 4 with the same typed error. No version needs a superblock format bump: no file of format version 2 held a part block of any before it was defined.

### Primary-key filter, version 1

`granite_columnar::filter`, part of format version 5: a blocked bloom filter over the part's keys, its bits in lines of 64 bytes, each key's bits in one line, so a query reads one cache line of one filter block and allocates nothing (decision record [t1-3-4-primary-key-filter](decisions/t1-3-4-primary-key-filter.md) says why this kind; the comparison is `bench/results/t1-3-4-filter.md`).

- Size: the format constant Filter bits per key (section 2, 10) per row, rounded up to whole lines: L = ceil(10 · rows / 512) lines, at least 1. The header's rows give L, and L gives the filter blocks.
- Hash: h is the format's checksum of the key bytes alone (XXH3-128 with the default secret and seed 0, decision [0002](decisions/0002-checksum.md)), a `u128`. A filter of a later version may change the hash or its seed only with a new part format version.
- Line: the key's line is (h div 2^64) · L div 2^64, the high 64 bits of h multiplied by L, keeping the high 64 bits of the 128-bit product.
- Bits: x starts as h mod 2^32. Six times: bit x div 2^23 (0 to 511) of the line is set, then x becomes x · 0x9e3779b9 mod 2^32. Bit b of a line is bit b mod 8 (the bit of value 2^(b mod 8)) of the line's byte b div 8. A key may set the same bit twice.
- Query: a key may be in the part if all six of its bits are set in its line, and is not if any is clear. There are no false negatives; at 10 bits a key the measured rate of false positives is 0.96% to 0.97% (the report).
- Nothing depends on the platform's byte order or word size: the same keys give the same bytes everywhere (`crates/columnar/tests/golden/filter.hex`).

The writer builds the filter from the keys of the rows it writes, in any order, so the bytes depend only on the keys. A reader of the whole part checks that every key passes it (Format, version 5, above). `Header::filter` gives a key's filter block and the line's offset in it, and `filter::contains` answers from those 64 bytes.

### Read paths

Point read by primary key:
1. Memtables.
2. Row cache (below).
3. For each level, newest first: skip parts whose key range excludes the key, check the key's line of the filter (one cache line of one filter block), binary-search the key index, read and decode the key chunk to find the row ordinal, then read the chunk of each requested group and decode the single row.
4. Stop at the first hit (`immutable`) or first version with `_ts <= snapshot` (`versioned`).

`granite_lsm::lookup` reads a batch of keys of one tree this way, with no row cache yet (T1.3.9) and no snapshot (T3.1.1):

- Start. `Lookup::start` begins a batch, and `Lookup::add` adds one key, a slice of its own: hashing it, searching the memtables and copying a row of up to 64 KiB out of them, or searching the manifest, takes too long for a batch of 1,000 keys in one slice. Each key takes its row from the memtables, or pins the parts whose manifest key range holds it, newest first (`Manifest::for_key`): every part of level 0 and at most one of each level below. From the start to the last key's add the tree takes no write and does not beat, so every key reads the same moment. After that the steps may span ops: a flush or compaction installed between two rounds leaves the pinned parts' blocks in place until a checkpoint, and the rows stay those of the moment the keys were added. A key outside every part's range, such as a time-ordered id newer than every part, probes no filter and reads nothing: the uniqueness check of an insert (section 4, Uniqueness checks) is this lookup.
- Steps. Like a scan, the lookup does no I/O. A step moves keys on as far as the block cache lets them, through the part's header, its filter line, the key index blocks up to the key chunk's, the key chunk's entry in the ordinal index, the key chunk, then for each group that holds a table column a binary search of the group's entries and the chunk's data block. It returns every block the keys wait for at once, to be submitted together; each completed read is handed back, put in the block cache and taken by the key that asked for it then. A round reads each block once: a key that needs a block another key asked for in the round does not ask again, keeps its stage and takes the block from the cache in a later step, or reads it itself if the cache let it go; a key whose part's header another key's slot is decoding waits for that slot. The round's reads are found by address in an open-addressing table with a fixed hash, sized when the lookup is built, and a completed read serves only its own key, so a call stays short however many keys wait for the block. A key reads its groups' data blocks in one round, after their entries are known, and a block that holds several of its groups' chunks once; `_ts`, a group of its own under `columnar`, is not read. With a cache that holds a round's blocks, a batch takes as many rounds as its slowest key: in a round every key that waits for nothing moves on.
- Bounds. A step takes at most 16 blocks from the cache or asks for them, counting a key that waits for another's; a completed read is taken in its own call. A key whose search of its groups' entries or whose groups' data blocks reach that bound part-way stops there and goes on at the same group in the next step, before the round's reads go out, so they still go in one submission. Any other visit moves the pass on to the next key, also when the step's work went on finding blocks other keys asked for: a step moves a key on or passes it, and a key that waits on others' reads cannot hold the pass. A group chunk's columns are found in one pass over it, as a scan's are. A key holds a decoded header while it reads its part; the lookup keeps a fixed number of them, taken in turn, so a header decoded stays until the others have been used, and a key whose part's header has no free slot waits for a later pass. Every buffer is sized when the lookup is built, for a batch of keys and the tree's schema; a step allocates nothing.
- A step returns `Expired` once a checkpoint has started since the lookup did, as a scan's does, and drops the reads that complete after it: the caller starts it again. A part that breaks the format ends the batch with `Corrupt`.
- Device reads of a hit, with filters, index blocks and key chunks cached, are as expected above, one per group whose chunk is not in a block already read; a key chunk not cached costs one read more, a round before (T1.3.5's counter tests). Its own whole-block reads go through the grid; partial chunk reads (`granite_columnar::read`, T1.3.8) are not used by the lookup yet.

Because point reads hit data of any age uniformly, deep levels matter as much as shallow ones:
- **Filters:** about 10 bits per key. Filter blocks are cached, not pinned, so the filter cache needs its own memory budget; an uncached filter costs one extra read. With seven levels a miss-everywhere lookup probes up to seven filters.
- **Row cache:** a fixed-size cache of decoded latest versions by primary key, per shard, for hot rows such as balances in derived tables. Invalidated by writes on the same thread, so it needs no locking.
- **Parallel I/O:** all chunk reads for one lookup, and all lookups in one batch, are submitted to io_uring together.

Scan: `granite_lsm::scan`, a k-way merge of a tree's memtables and parts, the newest source first on equal keys: the memtables, the level-0 parts newest first, then one source per deeper level, whose parts are disjoint and read in key order. A range has a lower and an upper bound, each absent, inclusive or exclusive, and a time range.

- Snapshot. When it starts, a scan pins the parts whose key range meets its range and whose timestamp range meets its time range, and copies the memtables' rows in its range (the memtable delta of document 05 section 4). The copy goes into a buffer of twice a memtable's capacity, allocated when the scan is built; a row takes fewer bytes there than in a memtable's arena, so the copy always fits. A part outside the ranges is never opened. A write, flush or compaction after the start changes nothing the scan returns.
- Steps. The scan does no I/O. A step returns the next row, a block to read, `Chunk` when it loaded a chunk or searched a key index block and has nothing else to return, or `Corrupt` with the typed error of a part that breaks the format (section 4, Reading), after which it returns nothing more. A step loads at most one chunk, or searches one key index block, or skips rows below the range within one key chunk, and merges at most one row, so the caller yields between steps. A scan enters each part through its key index: it searches the index for the last key chunk whose first key is at or below the greater of the range's first key and the part's manifest `key_min`, and reads from there. Each source of a scan keeps one key chunk and one chunk per group, in buffers sized for the tree's schema when the scan is built; after the start it allocates nothing.
- Expiry: one snapshot per checkpoint interval. A compaction releases the blocks of the parts it removes, and a released block is reused only after the next checkpoint is durable (section 2, Free set). So a scan reads its snapshot until a checkpoint starts. It checks twice:
  - when a step would ask for a block, it returns `Expired` instead;
  - when a read completes, the scan drops the bytes and returns `Expired` if a checkpoint has started since the pin. A read issued before the checkpoint may complete after it is durable and after a write to the reused block. An expired scan's read that fails its checksum is therefore not taken for damage.

  The caller starts a new scan after the last key it returned and gets every later row once. Holding blocks back for open scans instead would make the free set depend on which scans ran on a replica, and the grids would differ.
- A part's rows outside its manifest key range, a clipped part's invisible rows, are skipped like rows outside the scan's range, and once a row is past it the rest of the part is not read. A point read is a scan of one key.
- A time range selects whole memtables and parts, by their timestamp ranges. A scan reads every group's chunks of the rows it returns; reading only the requested columns, and granule pruning by skip indexes (T6.1.3), come later.

### Level-dependent encoding

Point reads want random access into a chunk; scans want maximum compression. So:
- Levels 0 and 1: lightweight encodings only, all random-access: plain, frame-of-reference with bit-packing, dictionary, fixed-width.
- Deeper levels: add delta and double-delta for sorted and time columns, RLE, FSST for strings, then LZ4.
- Bottom level, optionally: ZSTD.

Codec choice per column chunk is made by a deterministic rule from the data (not by a timed trial), so replicas agree.

### Lightweight codecs, version 1

`granite_columnar::codec`. A column chunk is one column's values for a chunk's rows, each value its storage representation of `width` bytes (document 03 section 2.2). Encoded, it is a codec id (`u8`), the codec's parameters, then its data; every field is little-endian. A reader takes the rows and the width from the part and checks the encoding against them. It reads the value at any row without decoding the others.

| Id | Codec | Parameters | Data |
|---|---|---|---|
| 0 | plain | none | the values, one after another |
| 1 | fixed-width | bytes per value k (`u8`, 0 to 8), then the reference (`width` bytes) | each value minus the reference, in k bytes |
| 2 | frame of reference with bit-packing | bits per value b (`u8`, 0 to 64), then the reference (`width` bytes) | each value minus the reference, in b bits |
| 3 | dictionary | entries d (`u32`, 1 to the rows; 0 only for no rows), then the d distinct values in ascending byte order | each value's index among the entries, in the fewest bits that hold d - 1 |

- Codecs 1 and 2 read a value as an unsigned little-endian integer of `width` bytes, at most 16, and subtract modulo 2^(8·width). The reference starts the shortest arc of that circle that holds every value of the chunk. The values are sorted, and the arc starts after the widest gap between neighbours: the gap that wraps around from the largest value back to the smallest counts first, and a later gap replaces it only if it is wider. So small signed values pack as tightly as small unsigned ones, and the codec does not need the column's type.
- Packed fields, codec 2's values and codec 3's indexes, are little-endian: field i takes bits i·b to i·b + b - 1 of the data, counting from bit 0 of its first byte. Codec 1's k bytes per value are the same layout with b = 8k. The data takes as many bytes as its fields need, rounded up to whole bytes, and the unused bits of the last byte are zero.
- Reading the value at row i reads the parameters, at most 9 bytes of data (one packed field), and for codec 3 one entry. A plain value is read as its own `width` bytes. None of this depends on the chunk's rows.
- A reader refuses with a typed error: an unknown id; parameters or data that run past the chunk; codec 1 or 2 with values wider than 16 bytes or more than 64 bits; a dictionary with more entries than rows, or none for a chunk with rows; and, when the value is read, an index that names no entry.

The choice rule. The writer encodes each column chunk with the codec whose encoding is shortest, parameters included, and on a tie with the lower id. Plain always applies. Codecs 1 and 2 apply only to values of at most 16 bytes that differ from the reference by at most 64 bits. The rule reads nothing but the values, so the same values always give the same codec and the same bytes, on every platform. Codec 1 wins over codec 2 when the bits needed are a multiple of 8, and also when packing saves no whole byte, which can happen only in a chunk of fewer than 8 rows. Levels 0 and 1 use these four codecs; the deeper levels' codecs (T6.1.1) will take new ids.

### Nullable and variable-length column chunks

`granite_columnar::codec::{encode_values, Values}`, part of format versions 4 and 5. A Nullable, String or Bytes column's chunk is made of the column chunks above, one after another, each with its own codec, picked by the rule:

- Nullable: first the validity chunk, each row's flag (width 1: 1 present, 0 null), then the chunk of the inner type's values. A null's value is zero bytes in a fixed-width values chunk and empty in a String or Bytes chunk, so the same values always give the same bytes, whatever the row held in a null's slot. The rule makes the validity chunk 1 bit a row (codec 2) when a chunk of 4 rows or more mixes nulls and values, and no data bytes at all (codec 2 with 0 bits, 3 bytes in all) when every row of a chunk of 3 rows or more is null or none is.
- String(max) and Bytes(max): the offsets chunk, each value's end in the contents (width 4, `u32`, the first value starting at 0), then the contents, the values one after another. The contents' length is the last end, and 0 for a chunk of no rows.

Reading the value at row i reads its flag, its end and the end before it, and its contents, never the values before it: one packed field each, so the bytes touched are the parameters, the last end, at most 36 bytes and the value. A reader refuses with a typed error: a flag other than 0 or 1; a last end past the chunk's bytes; and, when a value is read, an end before the value's start (offsets that do not ascend, including ends that wrap around 2^32 through a codec's reference), an end past the contents, a value longer than `max`, a null whose value is not zero or whose contents are not empty, and a String value that is not UTF-8. The writer refuses, before it writes anything, a value longer than `max` and a String value that is not UTF-8; such a value is never stored.

### Uniqueness checks

Inserting into a table requires proving the primary key is absent, which is a point read. Mitigations:
- Client-generated time-ordered ids (as TigerBeetle recommends). New keys are above every older part's key range, so the check prunes on key range alone and touches no filter.
- Filters for everything else.
- An "insert, replace if exists" mode on versioned tables skips the check.

## 5. Table kinds in storage

| | `immutable` | `versioned` |
|---|---|---|
| Sort key | (token, pk) | (token, pk, _ts desc) |
| Update, delete | rejected | new version, tombstone |
| Compaction | re-sort, re-encode | additionally drops versions older than the retention horizon when a newer version exists |
| Retention | forever, or drop by time segment | horizon per table, or keep all |

Time segments (`granite_lsm::segment`, T6.1.5): a table may declare a time bucket on a `Timestamp` column of its primary key (document 03 section 1.1, `time bucket <column> every <width> ms`). Each bucket is a separate tree, which gives cheap retention (drop a tree, T7.2.5) and time-range pruning that survives full compaction.

- Boundaries. A row whose time column holds t, in the column's units of 10^-p seconds, belongs to bucket `floor(t / w)`, w being the width in those units, a whole number the schema checks. The bucket depends on the value and the schema alone, so every replica puts a row in the same bucket. Buckets are numbered as `u64`s with the sign bit flipped, so they sort as their times do, negative times included.
- Creation. The first row written to a bucket creates it, at that op and its commit timestamp, and the manifest gives it a tree (section 3, Manifest). Nothing creates or closes a bucket by time passing: every decision about buckets is a function of the ops.
- Open buckets. A segmented table has a pool of `time_buckets_open_max` (64, document 03 section 8) trees with their memtables, sized when it is built. A write goes to the tree of its bucket's open bucket. A write to a bucket that is not open opens it in a pool tree not in use, under the bucket's tree id, so a late row for an old bucket is accepted into that bucket and its rows join the bucket's parts. After the beat and the compactions at the start of each half interval (section 3), every open tree that has nothing in flight is released, in bucket order: both memtables empty, no flush, no compaction started, and no level over its target. A bucket nobody writes is released within about three intervals: the beat freezes its memtable, the next beat installs its part, and its level-0 compaction runs in the half after. A tree kept busy by compaction debt, a level over its target, stays open until the debt is paid. A tree is never released early by flushing it out of turn, which would break the pacing of section 3, Flush.
- The limit. A write to a bucket that is not open while every tree of the pool is busy is refused with a typed error and changes nothing; it is retried after the beats. That needs more than `time_buckets_open_max` distinct buckets busy at one op, roughly more than 64 buckets written within about three compaction intervals. A table writing bucket after bucket never reaches it, however many buckets it has. A new bucket is refused the same way when the manifest would be left without room for a part of every tree of the pool, which the next beat may flush: buckets never fill the manifest a flush needs.
- Reads. A point read is a scan of one key in the bucket of its time. A scan of a time range starts the trees of the buckets that meet it alone, in ascending bucket order, each in key order, and opens no part of another bucket, however far the trees are compacted. A bucket selects its rows whole; the caller's predicate keeps those within the range. The tree of a bucket that is not open is read from its parts. Each bucket is pinned when the scan reaches it, so a row written after the start into a bucket not reached yet is returned (to be pinned at the start, or filtered by `_ts`, once rows carry it). An expired scan resumes after its last key in the bucket it was reading.
- Uniqueness. The schema requires the time column in the primary key, ascending, in the partition key or right after it, and the validator enforces it (`TimeBucketKey`). So a key determines its bucket: no key is in two buckets, and the uniqueness check of an insert (section 4, Uniqueness checks) reads the tree of the key's bucket alone. And within a partition, key order is time order, so a scan of one partition in key order meets the buckets in ascending order and returns its rows in key order.

## 6. Secondary indexes

- Local to the shard. An index is an LSM tree with sort key `(token, indexed columns, pk)` and no value columns, or with covering columns if declared.
- Maintained in the same op as the base write, so always consistent.
- Global (cross-tablet) lookups by a non-partition column fan out to all tablets. A true global index is a table partitioned by the indexed column, maintained by a cross-shard transaction; deferred.

## 7. Checkpoint

Every fixed number of ops (bounded by WAL size minus the pipeline and one compaction interval):
1. Finish the flush the checkpoint op's beat started (section 3, Flush), so the parts hold every row up to the checkpoint op. The beat has installed the compactions of the half that ends at the checkpoint op. The next half's compactions start only after the checkpoint is durable (section 3, Compaction). Then flush pending manifest changes and then the free set to grid blocks (the manifest takes its blocks from the free set before the free set is encoded).
2. Write the client-session table.
3. Write the superblock with the new roots and checkpoint op.
4. Released blocks become reusable. A scan pinned before the checkpoint started has expired by then (section 4, Read paths).

`granite_lsm::checkpoint` runs steps 1, 3 and 4 in slices and does no I/O itself. Starting it starts the manifest's checkpoint; the free set's starts after the manifest's last block, and freezes the set. Each step then asks the caller for one thing, which the caller reports done before the next step: the write of one block it encoded into the caller's buffer (the manifest's log blocks, then the free set's chain from its last block to its first, so that each block can name the next), then a sync (every write asked for has completed, and an fsync after them), then the superblock update. The update writes the record with the next sequence number, the checkpoint op as both commit op and checkpoint op, the manifest reference naming the log's newest block and the free set reference naming the chain's first block; it is the commit point. Only when it has finished do the steps that free the blocks released before the checkpoint run. So the superblock never names a block that is not durable, and a block the previous checkpoint names is not overwritten before the new one is committed. Until the client-session tree exists, step 2 writes nothing and its reference is address 0. Every step, and the start, does at most a fixed amount of work, whatever the number of parts or the grid's size: a step encodes at most one block, and only the entries that block holds; it lets go of at most 200 blocks of an old log or changes a rewrite drops (`Manifest::tidy`); it releases one block of the free set's old encoding and takes one of the new; or it frees at most 1,000 bitset words of released blocks. Steps that need no I/O ask the caller for nothing (`Io::Work`), so the caller can yield between them. During a rewrite of the log, which encodes the live parts block by block, the manifest does not change, which holds because the shard applies no op until the checkpoint is committed.

The WAL is told each durable checkpoint (`Wal::checkpointed`), and from then on an append that would overwrite an op after the durable checkpoint fails an assertion. The shard's write entry point holds writes back before that: it takes op `n` only while `n` is at most the durable checkpoint op plus the WAL's slots. With the checkpoint interval bounded as above, that limit is reached only when a checkpoint is slower than the ops the WAL can hold after it.

The replica (`granite_vsr::replica`) checkpoints at each multiple of `checkpoint_interval_ops` (960 ops; the WAL holds 1,024, which leaves 64, more than the pipeline of 8), once the op is executed and its block written: the state machine writes its root block (`StateMachine::checkpoint`), then the superblock update names it as the manifest reference, with the checkpoint op as commit op and checkpoint op and the op's prepare header as checkpoint header. The replica executes nothing until the update has finished, then tells the WAL. Until the forest's checkpoint above is connected to it (T2.3.1), the root block is the only block a checkpoint writes, and the free set and client session table references are address 0.

Recovery: open superblock, load manifest and free set, replay WAL prepares after the checkpoint op.

In detail, recovery opens the superblock (section 2), reads the free set's chain from its reference into a set built empty, loads the manifest's log from its reference, and recovers the WAL (section 2, WAL recovery), whose head is at or past every acknowledged op. The memtables start empty. It starts the compactions that start after the durable checkpoint, as the checkpoint op did once it was durable, then replays each op from the checkpoint op plus one to the head, read from the WAL and applied as the first time, beats, flushes, compactions and checkpoints included. Every replica, and every recovery of the same file, applies the same ops to the same state, so the memtables, and the blocks they are flushed to, are the same. A flush or compaction cut short by a crash leaves blocks that the recovered free set holds as free; they are written again.

The `checkpoint` scenario of the seed runner (`granite_sim::checkpoint`) crashes a shard at any I/O boundary, the checkpoint's included, tears the writes in flight, recovers it from its data file alone and reads every key against the reference model of the ops up to the WAL's head. `bench/results/t1-2-6-checkpoint.md` gives the crash sites and the measurements.

## 8. Memory

All pools sized at startup from configuration: block cache, memtable arenas, compaction buffers, message pool, scan buffers. No allocation on the commit path after startup. Out-of-pool conditions are handled by backpressure, never by growing.

## 9. To verify before implementation

- TigerBeetle's free-set reservation scheme and compaction pacing ("beats" and "bars"), as a reference for deterministic allocation.
- Gate G1 experiment, redefined: for tables of 20, 50 and 100 columns at about 1 KiB per row, with point reads uniformly distributed over data of all ages, measure point-read latency, write amplification, space and scan speed for the `row`, `columnar` and a two-group layout. The outcome sets the recommended layout per workload and the chunk byte targets, and tells us whether the columnar projection is needed earlier than phase 6.
- Filter memory at scale: bits per key against cache budget for a shard holding billions of rows.
- The row limit and `_ts` (T1.3.3): **answered**. A part's largest row, `_ts` and every String and Bytes value at its maximum included, plus 1 plus its codec ids (one per column, two for a Nullable one) is at most 65,536 bytes (section 4, Format, version 5), but document 03 section 8 allowed a table row of 64 KiB without `_ts`, so the widest table row did not fit a part. The row limit of document 03 section 8 now counts `_ts` and this overhead, and `Table::validate` refuses a table whose largest row with them passes 64 KiB, so every table the schema admits fits a part; a chunk of one row keeps the bound of twice the chunk target.
- Relocatable parts (T1.3.10) against the grid block header: **answered**. A part block's header holds (part id, index) instead of its address, under its checksum, and a read checks the reference's checksum instead of the address, so moving a part rewrites only its header block (section 2, Grid; section 4, Relocatable parts).
