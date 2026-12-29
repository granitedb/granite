//! Point reads of a batch of keys (document 01 section 4, Read paths): for
//! each key the memtables, then each part whose manifest key range holds
//! it, newest first, through the part's filter, key index, key chunk and
//! the chunk of each group the row's table columns are in; the first hit
//! ends a key's read.
//!
//! Like a scan it does no I/O. A step advances the keys as far as the block
//! cache lets them, and returns every block the keys wait for at once, to
//! be submitted together; each completed read is handed back, cached, and
//! taken by the key that asked for it then. A round reads each block once:
//! a key that needs a block another key asked for in the round, or a header
//! another key's slot is decoding, waits for it and takes it in a later
//! step, from the cache, or reads it again if the cache let it go. With a
//! cache that holds a round's blocks, a batch of any size takes as many
//! rounds of reads as its slowest key, at most a few per part it enters.
//! Every buffer is sized when the lookup is built.
//!
//! A key that misses the row cache (T1.3.9) costs, per part it enters,
//! reads of the part's header, the filter block of its line, key index
//! blocks up to its key chunk's, the ordinal index blocks of the entries it
//! looks at, the key chunk's data block, and the data blocks of its
//! groups' chunks, each unless the block cache holds it. Its row's table
//! columns are read; `_ts` alone, a group of its own under `columnar`, is
//! not.

use granite_columnar::codec::Values;
use granite_columnar::filter;
use granite_columnar::part::{Entry, Error, Header, KEY_SIZE_MAX, Schema, TARGET};
use granite_storage::cache::Cache;
use granite_storage::grid::{BLOCK_SIZE, BlockType, HEADER_SIZE, Reference};

use crate::compaction::parts_bound;
use crate::manifest::{LEVELS, Manifest};
use crate::reader::{check, fixed, search, value};
use crate::tree::{TS, Tree};

/// Most parts a key's range can be in: every part of level 0 at its bound,
/// and one of each level below.
const CANDIDATES: usize = parts_bound(0) + LEVELS as usize - 1;

/// What a step of a lookup leads to.
#[derive(Debug, PartialEq, Eq)]
pub enum Step<'a> {
    /// Read these blocks, all submitted together, and hand each to
    /// [`Lookup::read`] by its place here.
    Read(&'a [(Reference, BlockType)]),
    /// Work done and more to do: step again.
    Busy,
    /// Every key's row is known: [`Lookup::get`].
    Done,
    /// A checkpoint started since the lookup did: start it again.
    Expired,
    /// A part breaks the format; the lookup returns nothing more.
    Corrupt(Error),
}

/// Counts since the lookup was built.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Blocks a step asked to read: the block cache did not hold them.
    pub reads: u64,
    /// Steps that returned [`Step::Read`].
    pub submissions: u64,
    /// Filter lines checked.
    pub probes: u64,
    /// Keys found in the memtables, and in a part.
    pub memtable_hits: u64,
    pub part_hits: u64,
}

/// Where a key's read is, in the part it is in.
#[derive(Clone, Copy, Debug)]
enum Stage {
    /// To the next part, or done if none is left.
    Next,
    /// The part's header, in a header slot.
    Header,
    Filter,
    /// Key index block `block`, whose first entry is key chunk `first`;
    /// `candidate` the last key chunk so far whose first key is at or below
    /// the key.
    KeyIndex {
        block: u32,
        first: u32,
        candidate: Option<u32>,
    },
    /// The entry of key chunk `k`.
    Ordinal(u64),
    KeyChunk(Entry),
    /// The row at `ordinal` of the part: each group's chunk.
    Groups(u64),
    Done,
}

/// Where a key's read of one group's chunk is.
#[derive(Clone, Copy, Debug)]
enum Group {
    /// The last entry whose first row is at or below the row is in
    /// `lo..hi`.
    Search {
        lo: u64,
        hi: u64,
    },
    Probing {
        lo: u64,
        hi: u64,
    },
    Found(Entry),
    /// The chunk's data block is being read for this key.
    Reading(Entry),
    Done,
}

/// What a read is for.
#[derive(Clone, Copy, Debug)]
enum Want {
    Header,
    /// The line at this offset of a filter block.
    Filter(usize),
    KeyIndex,
    /// An entry of the ordinal index: a key chunk's, or one group's.
    Ordinal,
    Probe(usize, u64),
    KeyChunk,
    /// Data block `b` of the part, for every group of the key reading it.
    Data(u32),
}

#[derive(Clone, Copy)]
struct Key {
    len: usize,
    hash: u128,
    /// The candidate parts, `next` of them visited.
    count: usize,
    next: usize,
    stage: Stage,
    /// The header slot held, and reads outstanding.
    slot: Option<usize>,
    waiting: u32,
    /// Where a step's work ended the key's search for its groups' entries,
    /// at group `g`, or its groups' data blocks, at `groups + g`: the pass
    /// goes on from there, in the same round, though reads are outstanding.
    cut: Option<u32>,
    /// The row's length, once found.
    found: Option<usize>,
}

/// A decoded header, of `part` once ready, and how many keys hold it.
struct Slot {
    part: Option<Reference>,
    ready: bool,
    holders: u32,
    header: Header,
}

/// Point reads of up to a batch of keys of one tree.
pub struct Lookup {
    schema: Schema,
    rows_max: u64,
    batch: usize,
    /// The groups a table row is in, and for each column after `_ts` where
    /// it goes in the row and where its contents wait for the heap.
    groups: Vec<usize>,
    offsets: Vec<usize>,
    scratch: Vec<usize>,
    /// Where each column of a group chunk starts.
    starts: Vec<usize>,
    width: usize,
    /// Bytes of a row at its largest, without `_ts`.
    bound: usize,
    keys: Vec<u8>,
    states: Vec<Key>,
    candidates: Vec<(Reference, u64)>,
    reading: Vec<Group>,
    rows: Vec<u8>,
    value: Vec<u8>,
    slots: Vec<Slot>,
    /// Where the search for a free slot begins: the slots are taken in
    /// turn, so a header decoded stays for as long as the others last.
    free: usize,
    reads: Vec<(Reference, BlockType)>,
    wants: Vec<(usize, Want)>,
    /// This round's reads by address: open addressing with a fixed hash,
    /// an entry the round it was set in and the read's place; `round`
    /// counts the rounds, so a new round needs no clearing.
    asked: Vec<(u64, u32)>,
    round: u64,
    /// Reads of the last round not yet handed back.
    left: usize,
    /// The next key of the pass over the keys, whether the pass has begun,
    /// and whether it moved a key on.
    cursor: usize,
    begun: bool,
    progress: bool,
    epoch: u64,
    corrupt: Option<Error>,
    stats: Stats,
}

/// Work a step does at most: blocks taken from the cache or a read.
const STEP_WORK: u32 = 16;

impl Lookup {
    /// A lookup of up to `batch` keys of `tree`, holding at most `headers`
    /// decoded part headers at once: a batch whose keys enter more parts
    /// than that at once takes more rounds of reads.
    pub fn new(tree: &Tree, batch: usize, headers: usize) -> Lookup {
        assert!(batch > 0 && headers > 0);
        let schema = tree.schema().clone();
        let blocks = schema.blocks_max(tree.rows_max) as usize;
        let groups: Vec<usize> = (0..schema.groups.len())
            .filter(|&g| schema.groups[g] != [0])
            .collect();
        let offsets = schema.offsets();
        let width = schema.width() - TS;
        let mut scratch = vec![0; schema.columns.len()];
        let mut at = width;
        for (c, ty) in schema.columns.iter().enumerate().skip(1) {
            scratch[c] = at;
            at += ty.max().unwrap_or(0) as usize;
        }
        Lookup {
            batch,
            reading: vec![Group::Done; batch * groups.len()],
            starts: Vec::with_capacity(schema.groups.iter().map(Vec::len).max().unwrap_or(0)),
            groups,
            offsets,
            scratch,
            width,
            bound: at,
            keys: vec![0; batch * KEY_SIZE_MAX],
            states: Vec::with_capacity(batch),
            candidates: vec![(Reference::default(), 0); batch * CANDIDATES],
            rows: vec![0; batch * at],
            value: Vec::with_capacity(schema.columns.iter().map(|t| t.width()).max().unwrap_or(0)),
            slots: (0..headers)
                .map(|_| Slot {
                    part: None,
                    ready: false,
                    holders: 0,
                    header: Header::with_capacity(&schema, blocks),
                })
                .collect(),
            free: 0,
            reads: Vec::with_capacity(batch * (1 + schema.groups.len())),
            wants: Vec::with_capacity(batch * (1 + schema.groups.len())),
            asked: vec![(0, 0); (2 * batch * (1 + schema.groups.len())).next_power_of_two()],
            round: 0,
            left: 0,
            cursor: 0,
            begun: false,
            progress: false,
            epoch: 0,
            corrupt: None,
            stats: Stats::default(),
            rows_max: tree.rows_max,
            schema,
        }
    }

    pub fn stats(&self) -> Stats {
        self.stats
    }

    /// The reads of the last [`Step::Read`].
    pub fn reads(&self) -> &[(Reference, BlockType)] {
        &self.reads
    }

    /// Starts a batch, of no keys yet: [`Lookup::add`] adds them.
    pub fn start(&mut self, manifest: &Manifest) {
        self.states.clear();
        self.slots.iter_mut().for_each(|s| s.holders = 0);
        self.new_round();
        (self.left, self.cursor, self.begun, self.progress) = (0, 0, false, false);
        (self.epoch, self.corrupt) = (manifest.checkpoints(), None);
    }

    /// Adds `key`, of `tree` and the parts of `manifest`, to the batch, a
    /// slice of its own: its row is the memtables', or else is in the parts
    /// that hold the key in their range, newest first, which it pins. From
    /// [`Lookup::start`] to the last key's add, the tree takes no write and
    /// does not beat, so every key reads the same moment; then the steps
    /// may span ops.
    pub fn add(&mut self, tree: &Tree, manifest: &Manifest, key: &[u8]) {
        assert_eq!(tree.schema(), &self.schema, "a tree of the lookup's schema");
        assert_eq!(
            tree.rows_max, self.rows_max,
            "the lookup's headers hold the tree's parts"
        );
        assert_eq!(
            manifest.checkpoints(),
            self.epoch,
            "keys added before a checkpoint"
        );
        let i = self.states.len();
        assert!(i < self.batch, "at most a batch of keys");
        assert!(key.len() <= KEY_SIZE_MAX, "a key of {} bytes", key.len());
        self.keys[i * KEY_SIZE_MAX..][..key.len()].copy_from_slice(key);
        let mut state = Key {
            len: key.len(),
            hash: filter::hash(key),
            count: 0,
            next: 0,
            stage: Stage::Next,
            slot: None,
            waiting: 0,
            cut: None,
            found: None,
        };
        if let Some(row) = tree.get(key) {
            self.rows[i * self.bound..][..row.len()].copy_from_slice(row);
            (state.stage, state.found) = (Stage::Done, Some(row.len()));
            self.stats.memtable_hits += 1;
        } else {
            let candidates = &mut self.candidates[i * CANDIDATES..][..CANDIDATES];
            manifest.for_key(tree.id, key, |p| {
                candidates[state.count] = (p.header, p.size);
                state.count += 1;
            });
        }
        self.states.push(state);
    }

    /// A round of reads with none asked for yet.
    fn new_round(&mut self) {
        self.reads.clear();
        self.wants.clear();
        self.round += 1;
    }

    /// The row of key `i` without its `_ts`, once the lookup is done, or
    /// `None` when no row has the key.
    pub fn get(&self, i: usize) -> Option<&[u8]> {
        let state = &self.states[i];
        assert!(matches!(state.stage, Stage::Done), "the key's read is done");
        state.found.map(|len| &self.rows[i * self.bound..][..len])
    }

    /// The next step: blocks to read, more work, or the end.
    pub fn step(&mut self, manifest: &Manifest, cache: &mut Cache) -> Step<'_> {
        assert_eq!(self.left, 0, "every block asked for is read");
        if let Some(error) = self.corrupt {
            return Step::Corrupt(error);
        }
        if manifest.checkpoints() != self.epoch {
            return Step::Expired;
        }
        if !self.begun {
            self.new_round();
            (self.begun, self.progress) = (true, false);
        }
        let mut work = 0;
        while self.cursor < self.states.len() {
            let i = self.cursor;
            let state = self.states[i];
            if (state.waiting == 0 || state.cut.is_some()) && !matches!(state.stage, Stage::Done) {
                let moved = match state.cut {
                    Some(_) => self.groups(i, cache, &mut work),
                    None => self.advance(i, cache, &mut work),
                };
                match moved {
                    Err(error) => {
                        self.corrupt = Some(error);
                        return Step::Corrupt(error);
                    }
                    // Cut short, the key goes on from where it stopped.
                    Ok(true) => return Step::Busy,
                    // Otherwise the pass moves on, even if the step's work
                    // went on finding blocks other keys asked for.
                    Ok(false) => {}
                }
            }
            self.cursor += 1;
            if work >= STEP_WORK {
                return Step::Busy;
            }
        }
        (self.cursor, self.begun) = (0, false);
        if !self.reads.is_empty() {
            self.left = self.reads.len();
            self.stats.reads += self.reads.len() as u64;
            self.stats.submissions += 1;
            return Step::Read(&self.reads);
        }
        if self.states.iter().all(|s| matches!(s.stage, Stage::Done)) {
            return Step::Done;
        }
        // Keys waited for a header slot that others held until this pass.
        assert!(self.progress, "a pass without reads moves some key on");
        Step::Busy
    }

    /// Hands the lookup read `j` of the last [`Step::Read`]: the whole
    /// `block`, its grid header first, as the grid verified it. It goes in
    /// `cache`, and the key that asked takes it.
    pub fn read(&mut self, manifest: &Manifest, j: usize, block: &[u8], cache: &mut Cache) {
        self.left -= 1;
        if manifest.checkpoints() != self.epoch || self.corrupt.is_some() {
            // The block may have been reused: the step says Expired.
            return;
        }
        cache.insert(self.reads[j].0, &block[..BLOCK_SIZE]);
        let (i, want) = self.wants[j];
        self.states[i].waiting -= 1;
        if let Err(error) = self.take(i, want, &block[HEADER_SIZE..BLOCK_SIZE]) {
            self.corrupt = Some(error);
        }
    }

    /// Moves key `i` on as far as the block cache lets it, asking to read
    /// what it lacks; `true` if the step's work cut it short, each stage
    /// before having moved it on.
    fn advance(&mut self, i: usize, cache: &mut Cache, work: &mut u32) -> Result<bool, Error> {
        loop {
            let state = self.states[i];
            if state.waiting > 0 || matches!(state.stage, Stage::Done) {
                return Ok(false);
            }
            if *work >= STEP_WORK {
                return Ok(true);
            }
            let (part, _) = self.candidates[i * CANDIDATES + state.next.saturating_sub(1)];
            let slot = state.slot.unwrap_or(0);
            match state.stage {
                Stage::Done => unreachable!("a key done returns above"),
                Stage::Next => {
                    if let Some(s) = state.slot {
                        self.slots[s].holders -= 1;
                    }
                    let state = &mut self.states[i];
                    state.slot = None;
                    if state.next == state.count {
                        state.stage = Stage::Done;
                    } else {
                        (state.next, state.stage) = (state.next + 1, Stage::Header);
                    }
                    self.progress = true;
                }
                Stage::Header => {
                    // Taking a header moves its key on: none is here with a slot.
                    debug_assert!(state.slot.is_none());
                    let held = (self.slots.iter())
                        .position(|s| s.part == Some(part) && (s.ready || s.holders > 0));
                    if let Some(s) = held {
                        if !self.slots[s].ready {
                            // Another key's read of the header: wait for it.
                            *work += 1;
                            return Ok(false);
                        }
                        self.slots[s].holders += 1;
                        (self.states[i].slot, self.states[i].stage) = (Some(s), Stage::Filter);
                        self.progress = true;
                        continue;
                    }
                    let len = self.slots.len();
                    let Some(s) = (0..len)
                        .map(|o| (self.free + o) % len)
                        .find(|&s| self.slots[s].holders == 0)
                    else {
                        return Ok(false);
                    };
                    self.free = (s + 1) % len;
                    let slot = &mut self.slots[s];
                    (slot.part, slot.ready, slot.holders) = (Some(part), false, 1);
                    self.states[i].slot = Some(s);
                    self.progress = true;
                    let asked =
                        self.want(i, part, BlockType::PartHeader, Want::Header, cache, work)?;
                    assert!(asked, "one slot reads a part's header");
                }
                Stage::Filter => {
                    let h = &self.slots[slot].header;
                    let (b, at) = h.filter(state.hash);
                    let reference = h.blocks[b];
                    let want = Want::Filter(at);
                    if !self.want(i, reference, BlockType::PartData, want, cache, work)? {
                        return Ok(false);
                    }
                }
                Stage::KeyIndex { block, .. } => {
                    let h = &self.slots[slot].header;
                    let reference = h.blocks[(h.data_blocks + block) as usize];
                    let want = Want::KeyIndex;
                    if !self.want(i, reference, BlockType::PartData, want, cache, work)? {
                        return Ok(false);
                    }
                }
                Stage::Ordinal(k) => {
                    let h = &self.slots[slot].header;
                    let reference = h.blocks[h.place(k).0];
                    let want = Want::Ordinal;
                    if !self.want(i, reference, BlockType::PartData, want, cache, work)? {
                        return Ok(false);
                    }
                }
                Stage::KeyChunk(entry) => {
                    let reference = self.slots[slot].header.blocks[entry.block as usize];
                    let want = Want::KeyChunk;
                    if !self.want(i, reference, BlockType::PartData, want, cache, work)? {
                        return Ok(false);
                    }
                }
                Stage::Groups(_) => return self.groups(i, cache, work),
            }
        }
    }

    /// Moves key `i`'s reads of its row's groups on: each group's entry,
    /// then, once every entry is known, every chunk's data block, all in
    /// one round. A step's work may end them part-way, cached blocks taken
    /// or not; the key is then `cut` and the call `true`, and the pass goes
    /// on with it in the next step, from that group, before the round's
    /// reads go out. A group whose block another key asked for is passed
    /// over until a later round.
    fn groups(&mut self, i: usize, cache: &mut Cache, work: &mut u32) -> Result<bool, Error> {
        let n = self.groups.len();
        let slot = self.states[i].slot.expect("a slot");
        let from = self.states[i].cut.take().map_or(0, |c| c as usize);
        for k in from.min(n)..n {
            while let Group::Search { lo, hi } = self.reading[i * n + k] {
                if *work >= STEP_WORK {
                    self.states[i].cut = Some(k as u32);
                    return Ok(true);
                }
                let probe = if hi - lo > 1 { lo + (hi - lo) / 2 } else { lo };
                self.reading[i * n + k] = Group::Probing { lo, hi };
                let h = &self.slots[slot].header;
                let reference = h.blocks[h.place(probe).0];
                let want = Want::Probe(k, probe);
                if !self.want(i, reference, BlockType::PartData, want, cache, work)? {
                    self.reading[i * n + k] = Group::Search { lo, hi };
                    break;
                }
            }
        }
        if from < n && self.states[i].waiting > 0 {
            return Ok(false);
        }
        for k in from.saturating_sub(n)..n {
            let Group::Found(entry) = self.reading[i * n + k] else {
                continue;
            };
            if *work >= STEP_WORK {
                self.states[i].cut = Some((n + k) as u32);
                return Ok(true);
            }
            self.reading[i * n + k] = Group::Reading(entry);
            let reference = self.slots[slot].header.blocks[entry.block as usize];
            let want = Want::Data(entry.block);
            // A block this key asked for already serves this group too.
            if !self.want(i, reference, BlockType::PartData, want, cache, work)?
                && self.asked(reference).map(|j| self.wants[j].0) != Ok(i)
            {
                self.reading[i * n + k] = Group::Found(entry);
            }
        }
        if self.states[i].waiting == 0
            && self.reading[i * n..][..n]
                .iter()
                .all(|g| matches!(g, Group::Done))
        {
            self.finish(i);
        }
        Ok(false)
    }

    /// Block `reference` for key `i`: taken from `cache` now, or asked for
    /// in this round's reads; or, if another read of the round asks for it
    /// already, `false`, and the key waits for it without asking.
    fn want(
        &mut self,
        i: usize,
        reference: Reference,
        kind: BlockType,
        want: Want,
        cache: &mut Cache,
        work: &mut u32,
    ) -> Result<bool, Error> {
        *work += 1;
        if let Some(block) = cache.get(reference) {
            self.progress = true;
            self.take(i, want, &block[HEADER_SIZE..])?;
            return Ok(true);
        }
        let Err(h) = self.asked(reference) else {
            return Ok(false);
        };
        self.asked[h] = (self.round, self.reads.len() as u32);
        self.reads.push((reference, kind));
        self.wants.push((i, want));
        self.states[i].waiting += 1;
        Ok(true)
    }

    /// The place of `reference` in this round's reads, or the free entry of
    /// `asked` for it.
    fn asked(&self, reference: Reference) -> Result<usize, usize> {
        let mask = self.asked.len() - 1;
        // Fibonacci hashing: fixed, and spreads runs of addresses.
        let mut h = (reference.address.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 32) as usize & mask;
        loop {
            let (round, j) = self.asked[h];
            if round != self.round {
                return Err(h);
            }
            if self.reads[j as usize].0 == reference {
                return Ok(j as usize);
            }
            h = (h + 1) & mask;
        }
    }

    /// Key `i` takes the `content` of the block it wanted.
    fn take(&mut self, i: usize, want: Want, content: &[u8]) -> Result<(), Error> {
        let state = self.states[i];
        let s = state.slot.expect("a slot");
        if let Want::Header = want {
            let (part, size) = self.candidates[i * CANDIDATES + state.next - 1];
            let slot = &mut self.slots[s];
            slot.header.decode_into(content)?;
            check(&slot.header, size, &self.schema, self.rows_max)?;
            assert_eq!(slot.part, Some(part));
            slot.ready = true;
            self.states[i].stage = Stage::Filter;
            return Ok(());
        }
        let header = &self.slots[s].header;
        let key = &self.keys[i * KEY_SIZE_MAX..][..state.len];
        let stage = match (want, state.stage) {
            (Want::Filter(at), _) => {
                self.stats.probes += 1;
                let line = content.get(at..at + filter::LINE).ok_or(FILTER)?;
                match filter::contains(line.try_into().expect("a line"), state.hash) {
                    true => Stage::KeyIndex {
                        block: 0,
                        first: 0,
                        candidate: None,
                    },
                    false => Stage::Next,
                }
            }
            (
                Want::KeyIndex,
                Stage::KeyIndex {
                    block,
                    first,
                    mut candidate,
                },
            ) => {
                let (count, last, beyond) = search(content, key)?;
                candidate = last.map(|n| first + n).or(candidate);
                if !beyond && block + 1 < header.key_index_blocks {
                    Stage::KeyIndex {
                        block: block + 1,
                        first: first + count,
                        candidate,
                    }
                } else {
                    match candidate {
                        Some(k) if k < header.key_chunks => Stage::Ordinal(u64::from(k)),
                        Some(_) => return Err(KEY_INDEX),
                        // Below the part's first key: a clipped range.
                        None => Stage::Next,
                    }
                }
            }
            (Want::Ordinal, Stage::Ordinal(k)) => {
                let entry = header.entry(k, content)?;
                if entry.length as usize > TARGET {
                    return Err(Error::Corrupt("a chunk within the format's bound"));
                }
                Stage::KeyChunk(entry)
            }
            (Want::KeyChunk, Stage::KeyChunk(entry)) => {
                let chunk = header.chunk(&entry, content)?;
                match find(chunk, entry.rows, key, entry.first > 0)? {
                    Some(r) => self.enter_groups(i, s, entry.first + r)?,
                    None => Stage::Next,
                }
            }
            (Want::Probe(k, probe), Stage::Groups(ordinal)) => {
                let n = self.groups.len();
                let Group::Probing { mut lo, mut hi } = self.reading[i * n + k] else {
                    unreachable!("a group probing")
                };
                let entry = header.entry(probe, content)?;
                let next =
                    if entry.first <= ordinal && ordinal < entry.first + u64::from(entry.rows) {
                        Group::Found(entry)
                    } else if hi - lo <= 1 {
                        return Err(Error::Corrupt("a sequence's chunks hold the part's rows"));
                    } else {
                        match entry.first <= ordinal {
                            true => lo = probe,
                            false => hi = probe,
                        }
                        Group::Search { lo, hi }
                    };
                self.reading[i * n + k] = next;
                state.stage
            }
            (Want::Data(b), Stage::Groups(ordinal)) => {
                self.take_groups(i, s, b, ordinal, content)?;
                state.stage
            }
            _ => unreachable!("a read wanted at its stage"),
        };
        self.states[i].stage = stage;
        Ok(())
    }

    /// The stage of key `i` at row `ordinal` of the part in slot `s`: each
    /// group's search for its entry.
    fn enter_groups(&mut self, i: usize, s: usize, ordinal: u64) -> Result<Stage, Error> {
        let n = self.groups.len();
        let header = &self.slots[s].header;
        for (k, &g) in self.groups.iter().enumerate() {
            let (base, count) = header.sequence(1 + g);
            if count == 0 {
                return Err(Error::Corrupt("a sequence's chunks hold the part's rows"));
            }
            self.reading[i * n + k] = Group::Search {
                lo: base,
                hi: base + count,
            };
        }
        let row = &mut self.rows[i * self.bound..][..self.width];
        row.fill(0);
        if n == 0 {
            self.finish(i);
            return Ok(Stage::Done);
        }
        Ok(Stage::Groups(ordinal))
    }

    /// Takes from data block `b` the chunks of every group of key `i` that
    /// is reading it: the row's values, each in its place.
    fn take_groups(
        &mut self,
        i: usize,
        s: usize,
        b: u32,
        ordinal: u64,
        content: &[u8],
    ) -> Result<(), Error> {
        let n = self.groups.len();
        let header = &self.slots[s].header;
        let region = &mut self.rows[i * self.bound..][..self.bound];
        for k in 0..n {
            let Group::Reading(entry) = self.reading[i * n + k] else {
                continue;
            };
            if entry.block != b {
                continue;
            }
            let g = self.groups[k];
            if entry.length as usize > header.sequence_max(1 + g) {
                return Err(Error::Corrupt("a chunk within the format's bound"));
            }
            let chunk = header.chunk(&entry, content)?;
            // Each column's start once, as a scan finds them: parsing each
            // column from the chunk's start would parse every one before it.
            header.starts(g, entry.rows, chunk, &mut self.starts)?;
            let r = (ordinal - entry.first) as usize;
            for (j, &c) in self.schema.groups[g].iter().enumerate() {
                if c == 0 {
                    continue;
                }
                let ty = self.schema.column(c);
                let (values, _) = Values::parse(&chunk[self.starts[j]..], entry.rows as usize, ty)?;
                let at = self.offsets[usize::from(c)] - TS;
                let Some(v) = value(&values, r, fixed(ty.kind), &mut self.value)? else {
                    continue;
                };
                let inner = at + usize::from(ty.nullable);
                if ty.nullable {
                    region[at] = 1;
                }
                if fixed(ty.kind) {
                    region[inner..inner + v.len()].copy_from_slice(v);
                } else {
                    let scratch = self.scratch[usize::from(c)];
                    region[scratch..scratch + v.len()].copy_from_slice(v);
                    region[inner + 4..inner + 8].copy_from_slice(&(v.len() as u32).to_le_bytes());
                }
            }
            self.reading[i * n + k] = Group::Done;
        }
        Ok(())
    }

    /// Key `i`'s row is read: its String and Bytes contents move into the
    /// heap in column order.
    fn finish(&mut self, i: usize) {
        let region = &mut self.rows[i * self.bound..][..self.bound];
        let mut heap = self.width;
        for (c, ty) in self.schema.columns.iter().enumerate().skip(1) {
            // A null keeps its flag and slot zero.
            let null = ty.nullable && region[self.offsets[c] - TS] == 0;
            if fixed(ty.kind) || null {
                continue;
            }
            let inner = self.offsets[c] - TS + usize::from(ty.nullable);
            let len = u32::from_le_bytes(region[inner + 4..inner + 8].try_into().expect("4"));
            let scratch = self.scratch[c];
            region.copy_within(scratch..scratch + len as usize, heap);
            let offset = (heap - self.width) as u32;
            region[inner..inner + 4].copy_from_slice(&offset.to_le_bytes());
            heap += len as usize;
        }
        let state = &mut self.states[i];
        (state.stage, state.found) = (Stage::Done, Some(heap));
        if let Some(s) = state.slot.take() {
            self.slots[s].holders -= 1;
        }
        self.stats.part_hits += 1;
        self.progress = true;
    }
}

const FILTER: Error = Error::Corrupt("a filter block holds its lines");
const KEY_INDEX: Error = Error::Corrupt("a key index block holds its entries");

/// The row of `key` among a key chunk's `rows` keys, in order. A chunk the
/// key index led to, `indexed` past the part's first, starts at or below
/// the key.
fn find(chunk: &[u8], rows: u32, key: &[u8], indexed: bool) -> Result<Option<u64>, Error> {
    let corrupt = Error::Corrupt("a key chunk holds its keys");
    let mut at = 0;
    for r in 0..rows {
        let len = chunk.get(at..at + 2).ok_or(corrupt)?;
        let len = usize::from(u16::from_le_bytes([len[0], len[1]]));
        let k = chunk.get(at + 2..at + 2 + len).ok_or(corrupt)?;
        match k.cmp(key) {
            std::cmp::Ordering::Less => at += 2 + len,
            std::cmp::Ordering::Equal => return Ok(Some(u64::from(r))),
            std::cmp::Ordering::Greater if indexed && r == 0 => {
                return Err(Error::Corrupt("a key index names its chunks' first keys"));
            }
            std::cmp::Ordering::Greater => return Ok(None),
        }
    }
    Ok(None)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use granite_base::constants::FORMAT;
    use granite_columnar::codec::{Kind, Type};
    use granite_columnar::part::Layout;
    use granite_io::memory::SplitMix64;
    use granite_storage::free_set::FreeSet;
    use granite_storage::growth::GridSize;

    use super::*;
    use crate::manifest::Part;
    use crate::tree::tests::{Disk, compact, drive, free_set};

    use crate::tree::rows_limit;

    const INTERVAL: u64 = 4;

    fn env(name: &str) -> Option<u64> {
        std::env::var(name).ok().and_then(|v| v.parse().ok())
    }

    /// Steps `lookup` to its next round and hands back its reads from
    /// `disk`, each round's blocks distinct; returns how many it read, or
    /// `None` once the lookup is done.
    fn round(
        lookup: &mut Lookup,
        manifest: &Manifest,
        disk: &Disk,
        cache: &mut Cache,
    ) -> Option<usize> {
        let mut busy = 0;
        let reads = loop {
            match lookup.step(manifest, cache) {
                Step::Read(reads) => break reads.to_vec(),
                Step::Busy => {
                    busy += 1;
                    assert!(
                        busy <= steps_max(lookup),
                        "{busy} steps: the lookup does not move on"
                    );
                }
                Step::Done => return None,
                step => panic!("{step:?}"),
            }
        };
        let distinct: BTreeSet<u64> = reads.iter().map(|(r, _)| r.address).collect();
        assert_eq!(distinct.len(), reads.len(), "a round reads each block once");
        for (j, &(reference, kind)) in reads.iter().enumerate() {
            // The disk's blocks are those the tree wrote: the grid's check
            // of a block is the cache's assert on its checksum.
            assert_eq!(disk[&reference.address].0, kind);
            lookup.read(manifest, j, &block(disk, reference), cache);
        }
        Some(reads.len())
    }

    /// More busy steps than a round of `lookup` takes: a step does a step's
    /// work, and a key's work in a round is bounded by the parts it may
    /// enter and its groups' probes and blocks. A lookup that steps past it
    /// does not move on.
    fn steps_max(lookup: &Lookup) -> usize {
        let key = CANDIDATES * (8 + 40 * lookup.groups.len());
        2 + lookup.states.len() * key / STEP_WORK as usize
    }

    /// Runs a lookup of `keys` to its end, reading from `disk` through
    /// `cache`; returns each key's row and the reads of each round.
    pub(crate) fn look(
        lookup: &mut Lookup,
        tree: &Tree,
        manifest: &Manifest,
        disk: &Disk,
        cache: &mut Cache,
        keys: &[Vec<u8>],
    ) -> (Vec<Option<Vec<u8>>>, Vec<usize>) {
        lookup.start(manifest);
        keys.iter().for_each(|k| lookup.add(tree, manifest, k));
        let rounds = std::iter::from_fn(|| round(lookup, manifest, disk, cache)).collect();
        (rows(lookup, keys.len()), rounds)
    }

    fn rows(lookup: &Lookup, keys: usize) -> Vec<Option<Vec<u8>>> {
        (0..keys)
            .map(|i| lookup.get(i).map(<[u8]>::to_vec))
            .collect()
    }

    /// Flushes the rows `tree` took up to `op`, a beat, into a level 0 part.
    fn flush(
        tree: &mut Tree,
        set: &mut FreeSet,
        manifest: &mut Manifest,
        disk: &mut Disk,
        op: u64,
    ) {
        tree.beat(op, set, manifest).unwrap();
        drive(tree, set, disk, u64::MAX);
        tree.finish(set, manifest).unwrap();
    }

    fn key(k: u64) -> Vec<u8> {
        k.to_be_bytes().to_vec()
    }

    #[test]
    fn point_reads_give_the_model_across_flushes_and_compactions() {
        let seed = env("GRANITE_SEED").unwrap_or(0);
        let cases = env("GRANITE_CASES").unwrap_or(1);
        let ops = if cfg!(miri) { 24 } else { 1_000 };
        println!("lookup model test: GRANITE_SEED={seed} GRANITE_CASES={cases}, {ops} ops a case");
        let (mut reads, mut hits, mut deepest, mut spanning) = (0u64, 0u64, 0u8, 0u64);
        let mut wides = 0;
        for case in seed..seed + cases {
            let mut random = SplitMix64(case << 32);
            let mut pick = |n: u64| random.next_u64() % n;
            // A nullable Bytes after a String: a null's slot stays zero.
            let mut types = vec![
                Type::fixed(8),
                Type {
                    kind: Kind::String(40),
                    nullable: false,
                },
                Type {
                    kind: Kind::Bytes(200),
                    nullable: true,
                },
                Type {
                    kind: Kind::Fixed(2),
                    nullable: true,
                },
            ];
            let mut layout = match pick(3) {
                0 => Layout::Row,
                1 => Layout::Columnar,
                _ => Layout::Groups(vec![vec![0, 3], vec![1, 2]]),
            };
            // A wide table in some cases: a columnar row's groups outnumber
            // a step's work, and its chunks span blocks.
            let width = if cfg!(miri) { 40 } else { 400 };
            if pick(4) == 0 {
                types = (0..16 + pick(25))
                    .map(|c| Type {
                        kind: Kind::Bytes(width),
                        nullable: c % 3 == 1,
                    })
                    .collect();
                layout = [Layout::Row, Layout::Columnar][pick(2) as usize].clone();
            }
            let wide = types.len() > 4;
            wides += u64::from(wide);
            let schema = Schema::new(0, &types, layout);
            // A memtable holds `rows_max` rows: an interval inserts up to 12.
            let rows_max = 12 + pick(20);
            let mut tree = Tree::new(0, schema.clone(), 1 << 22, INTERVAL, rows_max);
            // A grid that grows, as no checkpoint frees a block.
            let mut set = FreeSet::new(GridSize::new(0, 1_000 * FORMAT.grid_growth_step));
            let (mut manifest, mut disk) = (Manifest::new(1_000), Disk::new());
            // Fewer header slots than parts a batch enters: keys wait for one.
            let mut lookup = Lookup::new(&tree, 64, 1 + pick(8) as usize);
            // A small cache lets index blocks go between rounds: keys then
            // wait on each other's reads in the search for their entries.
            let mut cache =
                Cache::new([8, 16, if cfg!(miri) { 16 } else { 248 }][pick(3) as usize]);
            let mut model = BTreeMap::new();
            // The lookup in flight: its keys, their rows when it started,
            // and the half intervals it has seen end.
            type Flight = (Vec<Vec<u8>>, Vec<Option<Vec<u8>>>, u64);
            let mut flight: Option<Flight> = None;
            for op in 1..=ops {
                if set.growth().is_some() {
                    set.grown();
                }
                for _ in 0..pick(4) {
                    let k = key(pick(400));
                    let mut row = Vec::new();
                    if wide {
                        let values: Vec<Vec<u8>> = (0..types.len())
                            .map(|c| vec![op as u8 ^ c as u8; pick(u64::from(width)) as usize])
                            .collect();
                        let cells: Vec<Option<&[u8]>> = (values.iter().zip(&types))
                            .map(|(v, t)| (!t.nullable || pick(4) > 0).then_some(&v[..]))
                            .collect();
                        schema.table_row(&cells, &mut row);
                        tree.insert(&k, &row, op).unwrap();
                        model.insert(k, row);
                        continue;
                    }
                    let b = vec![op as u8; pick(200) as usize];
                    let s = "x".repeat(pick(40) as usize);
                    let (f, n) = ((op * 7u64).to_le_bytes(), (op as u16).to_le_bytes());
                    let cells = [
                        Some(&f[..]),
                        Some(s.as_bytes()),
                        (pick(4) > 0).then_some(&b[..]),
                        (pick(4) > 0).then_some(&n[..]),
                    ];
                    schema.table_row(&cells, &mut row);
                    tree.insert(&k, &row, op).unwrap();
                    model.insert(k, row);
                }
                drive(&mut tree, &mut set, &mut disk, pick(2));
                let quota = tree.quota();
                compact(&mut tree, &mut set, &mut disk, pick(quota));
                if flight.is_none() && op % 2 == 1 {
                    // Some batches are runs of neighbouring keys, whose rows
                    // share chunks and blocks.
                    let len = 1 + pick(64);
                    let keys: Vec<Vec<u8>> = match pick(3) {
                        0 => (pick(450)..).take(len as usize).map(key).collect(),
                        _ => (0..len).map(|_| key(pick(450))).collect(),
                    };
                    lookup.start(&manifest);
                    keys.iter().for_each(|k| lookup.add(&tree, &manifest, k));
                    let rows = keys.iter().map(|k| model.get(k).cloned()).collect();
                    flight = Some((keys, rows, 0));
                }
                // A few rounds an op: a lookup spans flushes and compactions,
                // installed and their inputs released between its rounds.
                let mut done = false;
                if let Some((keys, expected, halves)) = &flight {
                    for _ in 0..1 + pick(2) {
                        if let Some(n) = round(&mut lookup, &manifest, &disk, &mut cache) {
                            reads += n as u64;
                            continue;
                        }
                        for (i, k) in keys.iter().enumerate() {
                            let row = lookup.get(i).map(<[u8]>::to_vec);
                            assert_eq!(row, expected[i], "case {case}, op {op}, key {k:?}");
                            hits += u64::from(row.is_some());
                        }
                        spanning += u64::from(*halves > 0);
                        done = true;
                        break;
                    }
                }
                if done {
                    flight = None;
                }
                let (beat, half) = (op.is_multiple_of(INTERVAL), op.is_multiple_of(INTERVAL / 2));
                drive(
                    &mut tree,
                    &mut set,
                    &mut disk,
                    if beat { u64::MAX } else { 0 },
                );
                compact(
                    &mut tree,
                    &mut set,
                    &mut disk,
                    if half { u64::MAX } else { 0 },
                );
                tree.beat(op, &mut set, &mut manifest).unwrap();
                if let Some((_, _, halves)) = &mut flight {
                    *halves += u64::from(half);
                }
                // A checkpoint, which lets blocks be reused, waits for the
                // lookup in flight.
                if beat && flight.is_none() {
                    // Every block written is a live part's: drop the rest.
                    let live: BTreeSet<u64> = manifest
                        .parts()
                        .flat_map(|p| {
                            let blocks = header(&disk, p).blocks.into_iter().map(|r| r.address);
                            blocks.chain([p.header.address])
                        })
                        .collect();
                    disk.retain(|a, _| live.contains(a));
                }
                if op < ops {
                    tree.compact(op, &mut set, &manifest).unwrap();
                }
            }
            deepest = deepest.max(manifest.parts().map(|p| p.level).max().unwrap_or(0));
        }
        println!(
            "{cases} cases, {wides} of a wide table: {hits} hits, {reads} blocks read, \
             {spanning} lookups across installs, deepest level {deepest}"
        );
        assert!(cfg!(miri) || deepest >= 2, "the parts reach level 2");
        assert!(cfg!(miri) || spanning > 0, "lookups span installs");
    }

    /// A tree of 7 parts of `rows` rows of 3 columns of `width` bytes in
    /// `layout`, part `p` holding the keys of `p` modulo 7 at level `p`.
    fn levels(layout: Layout, rows: u64, width: u32) -> (Tree, FreeSet, Manifest, Disk) {
        let types = [Type {
            kind: Kind::Bytes(width),
            nullable: false,
        }; 3];
        let schema = Schema::new(0, &types, layout);
        assert!(rows <= rows_limit(&schema));
        let capacity = u32::try_from(rows * (32 + 3 * u64::from(width + 8)) + (1 << 21)).unwrap();
        let mut tree = Tree::new(0, schema.clone(), capacity, INTERVAL, rows);
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(100), Disk::new());
        for p in 0..7u8 {
            let op = INTERVAL * (u64::from(p) + 1);
            for n in 0..rows {
                let v = vec![p ^ n as u8; width as usize];
                let mut row = Vec::new();
                schema.table_row(&[Some(&v), Some(&v), Some(&v)], &mut row);
                tree.insert(&key(7 * n + u64::from(p)), &row, op).unwrap();
            }
            flush(&mut tree, &mut set, &mut manifest, &mut disk, op);
            let part = manifest.level(0, 0).next().unwrap().clone();
            manifest.remove(&part);
            manifest.add(Part { level: p, ..part }).unwrap();
        }
        (tree, set, manifest, disk)
    }

    fn header(disk: &Disk, part: &Part) -> Header {
        Header::decode(&disk[&part.header.address].1[HEADER_SIZE..]).unwrap()
    }

    fn block(disk: &Disk, reference: Reference) -> Vec<u8> {
        let mut sealed = disk[&reference.address].1.clone();
        sealed[..16].copy_from_slice(&reference.checksum.to_le_bytes());
        sealed
    }

    /// Caches every part's header, index and filter blocks and the data
    /// blocks of its key chunks; returns those data blocks.
    fn warm(manifest: &Manifest, disk: &Disk, cache: &mut Cache) -> BTreeSet<u64> {
        let mut keyed = BTreeSet::new();
        for part in manifest.parts() {
            cache.insert(part.header, &block(disk, part.header));
            let h = header(disk, part);
            for &r in &h.blocks[h.data_blocks as usize..] {
                cache.insert(r, &block(disk, r));
            }
            for k in 0..u64::from(h.key_chunks) {
                let ordinal = block(disk, h.blocks[h.place(k).0]);
                let entry = h.entry(k, &ordinal[HEADER_SIZE..]).unwrap();
                let r = h.blocks[entry.block as usize];
                cache.insert(r, &block(disk, r));
                keyed.insert(r.address);
            }
        }
        keyed
    }

    /// The data blocks of the chunks of row `ordinal`'s table columns.
    fn row_blocks(disk: &Disk, part: &Part, ordinal: u64) -> Vec<Reference> {
        let h = header(disk, part);
        let mut blocks = Vec::new();
        for g in 0..h.schema.groups.len() {
            if h.schema.groups[g] == [0] {
                continue;
            }
            let (base, count) = h.sequence(1 + g);
            let entry = (base..base + count)
                .map(|e| {
                    h.entry(e, &block(disk, h.blocks[h.place(e).0])[HEADER_SIZE..])
                        .unwrap()
                })
                .find(|e| e.first <= ordinal && ordinal < e.first + u64::from(e.rows))
                .unwrap();
            blocks.push(h.blocks[entry.block as usize]);
        }
        blocks
    }

    #[test]
    fn a_hit_reads_one_block_a_group_with_indexes_and_key_chunks_cached() {
        // Under Miri, the fewest rows that put the hit's chunks past the key
        // chunks' block: the rows' chunks in a row part, each column's in a
        // columnar one.
        let (rows, width, levels_tried) = if cfg!(miri) {
            ([15, 46], 3_000, 1)
        } else {
            ([2_000; 2], 300, 7)
        };
        for (layout, rows) in [Layout::Row, Layout::Columnar].into_iter().zip(rows) {
            let groups = if layout == Layout::Row { 1 } else { 3 };
            let (tree, _set, manifest, disk) = levels(layout.clone(), rows, width);
            let mut cache = Cache::new(if cfg!(miri) { 128 } else { 504 });
            let keyed = warm(&manifest, &disk, &mut cache);
            let mut lookup = Lookup::new(&tree, 1, 8);
            for level in 7 - levels_tried..7u8 {
                // Near the part's end: past its key chunks' blocks.
                let n = rows - 3;
                let k = key(7 * n + u64::from(level));
                let part = manifest.level(0, level).next().unwrap().clone();
                let chunks = row_blocks(&disk, &part, n);
                assert_eq!(chunks.len(), groups);
                assert!(
                    chunks.iter().all(|r| !keyed.contains(&r.address)),
                    "{chunks:?}"
                );
                assert_eq!(
                    chunks
                        .iter()
                        .map(|r| r.address)
                        .collect::<BTreeSet<_>>()
                        .len(),
                    groups
                );
                let before = lookup.stats();
                let (row, rounds) = look(
                    &mut lookup,
                    &tree,
                    &manifest,
                    &disk,
                    &mut cache,
                    std::slice::from_ref(&k),
                );
                assert!(row[0].is_some());
                assert_eq!(rounds, [groups], "{layout:?} level {level}");
                assert_eq!(lookup.stats().reads - before.reads, groups as u64);
                assert_eq!(lookup.stats().submissions - before.submissions, 1);

                // Its key chunk not cached: one read more, a round before.
                let h = header(&disk, &part);
                let at = (0..u64::from(h.key_chunks))
                    .map(|e| {
                        h.entry(e, &block(&disk, h.blocks[h.place(e).0])[HEADER_SIZE..])
                            .unwrap()
                    })
                    .find(|e| e.first <= n && n < e.first + u64::from(e.rows))
                    .unwrap();
                let key_block = h.blocks[at.block as usize];
                cache.release(key_block.address);
                chunks.iter().for_each(|r| cache.release(r.address));
                let (row, rounds) = look(&mut lookup, &tree, &manifest, &disk, &mut cache, &[k]);
                assert!(row[0].is_some());
                assert_eq!(rounds, [1, groups], "{layout:?} level {level}");
                cache.insert(key_block, &block(&disk, key_block));
                chunks.iter().for_each(|r| cache.release(r.address));
            }
        }
    }

    #[test]
    fn a_key_above_every_part_reads_nothing_and_probes_no_filter() {
        let (rows, width) = if cfg!(miri) { (10, 30) } else { (200, 30) };
        let (tree, _set, manifest, disk) = levels(Layout::Row, rows, width);
        let mut cache = Cache::new(8);
        let mut lookup = Lookup::new(&tree, 1, 8);
        // A time-ordered id newer than every part's.
        let newer = key(7 * rows + 1_000);
        let (row, rounds) = look(&mut lookup, &tree, &manifest, &disk, &mut cache, &[newer]);
        assert_eq!((row, rounds), (vec![None], vec![]));
        assert_eq!((lookup.stats().reads, lookup.stats().probes), (0, 0));
    }

    /// A part whose key index takes two blocks: about 15,000 keys of the
    /// longest size. A scan and a lookup share the search of a key index
    /// block; the lookup finds keys indexed in either.
    #[test]
    #[cfg_attr(miri, ignore = "two key index blocks take 15,000 keys of 528 bytes")]
    fn a_lookup_searches_a_second_key_index_block() {
        let rows = 15_200u64;
        let schema = Schema::new(0, &[Type::fixed(8)], Layout::Row);
        assert!(rows <= rows_limit(&schema));
        // The even keys are the part's.
        let long = |i: u64| [vec![b'k'; KEY_SIZE_MAX - 8], (2 * i).to_be_bytes().to_vec()].concat();
        let odd = |i: u64| {
            [
                vec![b'k'; KEY_SIZE_MAX - 8],
                (2 * i + 1).to_be_bytes().to_vec(),
            ]
            .concat()
        };
        let row = |i: u64| {
            let mut row = Vec::new();
            schema.table_row(&[Some(&i.to_le_bytes())], &mut row);
            row
        };
        let capacity = u32::try_from(rows * (KEY_SIZE_MAX as u64 + 64) + (1 << 21)).unwrap();
        let mut tree = Tree::new(0, schema.clone(), capacity, INTERVAL, rows);
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        for i in 0..rows {
            tree.insert(&long(i), &row(i), 1).unwrap();
        }
        flush(&mut tree, &mut set, &mut manifest, &mut disk, INTERVAL);
        let part = manifest.parts().next().unwrap().clone();
        assert_eq!(header(&disk, &part).key_index_blocks, 2);
        let mut cases: Vec<(Vec<u8>, Option<Vec<u8>>)> = (0..rows)
            .step_by(97)
            .chain([rows - 1])
            .map(|i| (long(i), Some(row(i))))
            .collect();
        cases.extend((0..rows).step_by(1_001).map(|i| (odd(i), None)));
        let keys: Vec<Vec<u8>> = cases.iter().map(|(k, _)| k.clone()).collect();
        let mut lookup = Lookup::new(&tree, keys.len(), 8);
        let mut cache = Cache::new(64);
        let (found, _) = look(&mut lookup, &tree, &manifest, &disk, &mut cache, &keys);
        let expected: Vec<Option<Vec<u8>>> = cases.into_iter().map(|(_, r)| r).collect();
        assert_eq!(found, expected);
    }

    /// A key whose row has more groups than a step's work: its groups' data
    /// blocks, all cached but the first and last that hold no key chunk,
    /// take several steps and one submission. Its first read is outstanding
    /// when a step ends its groups part-way.
    #[test]
    fn a_key_of_many_groups_reads_its_missing_block_in_one_submission() {
        // Under Miri the groups' chunks take two blocks, the first with the
        // key chunks: the key's later groups wait for its own read of the
        // second.
        let (columns, rows) = (40, if cfg!(miri) { 300 } else { 2_000 });
        let (tree, manifest, disk, part, written) = wide(columns, rows);
        let n = rows - 1;
        let last = &written[n as usize];
        let chunks = row_blocks(&disk, &part, n);
        assert_eq!(chunks.len(), columns);
        let keyed = key_chunk_block(&disk, &part, n).address;
        let others: Vec<u64> = chunks
            .iter()
            .map(|r| r.address)
            .filter(|&a| a != keyed)
            .collect();
        let missing = BTreeSet::from([others[0], others[others.len() - 1]]);
        assert_eq!(missing.len(), if cfg!(miri) { 1 } else { 2 });
        let mut cache = Cache::new((disk.len() + 1).next_multiple_of(8));
        cache.insert(part.header, &block(&disk, part.header));
        for &r in header(&disk, &part)
            .blocks
            .iter()
            .filter(|r| !missing.contains(&r.address))
        {
            cache.insert(r, &block(&disk, r));
        }
        let mut lookup = Lookup::new(&tree, 1, 8);
        lookup.start(&manifest);
        lookup.add(&tree, &manifest, &key(n));
        let (mut busy, mut rounds) = (0, Vec::new());
        loop {
            match lookup.step(&manifest, &mut cache) {
                Step::Busy => {
                    busy += 1;
                    assert!(
                        busy <= steps_max(&lookup),
                        "{busy} steps: the lookup does not move on"
                    );
                }
                Step::Read(reads) => {
                    let reads = reads.to_vec();
                    rounds.push(reads.len());
                    for (j, &(r, _)) in reads.iter().enumerate() {
                        lookup.read(&manifest, j, &block(&disk, r), &mut cache);
                    }
                }
                Step::Done => break,
                step => panic!("{step:?}"),
            }
        }
        println!("{columns} groups: {busy} busy steps, rounds {rounds:?}");
        assert_eq!(rounds, [missing.len()]);
        assert_eq!(lookup.stats().submissions, 1);
        // A probe and a data block a group, each a unit of a step's work.
        assert!(
            busy >= 2 * columns / STEP_WORK as usize,
            "{busy} busy steps"
        );
        assert_eq!(lookup.get(0), Some(&last[..]));
    }

    /// A tree of one part at level 0 of `rows` rows of `columns` columns of
    /// 16 random bytes, columnar, key `n` the row `n`; and each row.
    fn wide(columns: usize, rows: u64) -> (Tree, Manifest, Disk, Part, Vec<Vec<u8>>) {
        let schema = Schema::new(0, &vec![Type::fixed(16); columns], Layout::Columnar);
        assert!(rows <= rows_limit(&schema));
        let capacity = u32::try_from(rows * (64 + 17 * columns as u64) + (1 << 21)).unwrap();
        let mut tree = Tree::new(0, schema.clone(), capacity, INTERVAL, rows);
        let (mut set, mut manifest, mut disk) = (free_set(), Manifest::new(10), Disk::new());
        let mut random = SplitMix64(0x7135);
        let mut written = Vec::new();
        for n in 0..rows {
            let cells: Vec<[u8; 16]> = (0..columns)
                .map(|_| {
                    (u128::from(random.next_u64()) << 64 | u128::from(random.next_u64()))
                        .to_le_bytes()
                })
                .collect();
            let cells: Vec<Option<&[u8]>> = cells.iter().map(|c| Some(&c[..])).collect();
            let mut row = Vec::new();
            schema.table_row(&cells, &mut row);
            tree.insert(&key(n), &row, 1).unwrap();
            written.push(row);
        }
        flush(&mut tree, &mut set, &mut manifest, &mut disk, INTERVAL);
        let part = manifest.parts().next().unwrap().clone();
        (tree, manifest, disk, part, written)
    }

    /// The data block of the key chunk that holds row `ordinal`.
    fn key_chunk_block(disk: &Disk, part: &Part, ordinal: u64) -> Reference {
        let h = header(disk, part);
        let (base, count) = h.sequence(0);
        let entry = (base..base + count)
            .map(|e| {
                h.entry(e, &block(disk, h.blocks[h.place(e).0])[HEADER_SIZE..])
                    .unwrap()
            })
            .find(|e| e.first <= ordinal && ordinal < e.first + u64::from(e.rows))
            .unwrap();
        h.blocks[entry.block as usize]
    }

    /// Keys of one batch whose rows share chunks, in a columnar table of 15
    /// to 32 columns: a key that finds its blocks asked for by another key
    /// moves the pass on, so the round's reads go out. Cold, with only the
    /// key chunk's block cached, and with the index blocks let go after
    /// each round: then a key waits on another's reads in the search for
    /// its groups' entries too.
    #[test]
    fn keys_that_share_blocks_do_not_hold_the_pass() {
        let (columns, batches): (&[usize], &[u64]) = if cfg!(miri) {
            (&[16], &[2])
        } else {
            (&[15, 16, 17, 32], &[2, 3])
        };
        let count = if cfg!(miri) { 600 } else { 1_200 };
        for &c in columns {
            let (tree, manifest, disk, part, written) = wide(c, count);
            let h = header(&disk, &part);
            for &batch in batches {
                let keys: Vec<Vec<u8>> = (count - batch..count).map(key).collect();
                let keyed = key_chunk_block(&disk, &part, count - 1);
                assert_eq!(keyed, key_chunk_block(&disk, &part, count - batch));
                for state in ["cold", "key chunk cached", "indexes let go"] {
                    let mut cache = Cache::new((disk.len() + 1).next_multiple_of(8));
                    if state == "key chunk cached" {
                        cache.insert(keyed, &block(&disk, keyed));
                    }
                    println!("{c} columns, {batch} keys, {state}");
                    let mut lookup = Lookup::new(&tree, keys.len(), 8);
                    lookup.start(&manifest);
                    keys.iter().for_each(|k| lookup.add(&tree, &manifest, k));
                    while round(&mut lookup, &manifest, &disk, &mut cache).is_some() {
                        if state == "indexes let go" {
                            let indexes = &h.blocks[h.data_blocks as usize..];
                            indexes.iter().for_each(|r| cache.release(r.address));
                        }
                    }
                    let expected: Vec<_> = (count - batch..count)
                        .map(|n| Some(written[n as usize].clone()))
                        .collect();
                    assert_eq!(
                        rows(&lookup, keys.len()),
                        expected,
                        "{c} columns, {batch} keys, {state}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_batch_of_1000_lookups_takes_the_rounds_of_its_slowest_key() {
        let (batch, rows) = if cfg!(miri) { (20, 10) } else { (1_000, 200) };
        let (tree, _set, manifest, disk) = levels(Layout::Columnar, rows, 30);
        let mut random = SplitMix64(0x7135);
        let keys: Vec<Vec<u8>> = (0..batch)
            .map(|_| key(random.next_u64() % (8 * rows)))
            .collect();
        // Room for every block: a round's stay cached until a later step.
        let mut cache = Cache::new(disk.len().next_multiple_of(8));
        let mut alone = Lookup::new(&tree, 1, 8);
        let slowest = keys
            .iter()
            .map(|k| {
                // A cold cache for each key.
                disk.keys().for_each(|&a| cache.release(a));
                look(
                    &mut alone,
                    &tree,
                    &manifest,
                    &disk,
                    &mut cache,
                    std::slice::from_ref(k),
                )
                .1
                .len()
            })
            .max()
            .unwrap();
        disk.keys().for_each(|&a| cache.release(a));
        let mut lookup = Lookup::new(&tree, batch, 8);
        let (found, rounds) = look(&mut lookup, &tree, &manifest, &disk, &mut cache, &keys);
        println!(
            "{batch} lookups: {} submissions, {} reads of {} blocks; the slowest key alone: {slowest}",
            rounds.len(),
            lookup.stats().reads,
            disk.len()
        );
        assert!(rounds.len() <= slowest, "{} rounds", rounds.len());
        assert_eq!(lookup.stats().submissions, rounds.len() as u64);
        assert!(lookup.stats().reads <= disk.len() as u64);

        // A cache that holds 8 blocks, less than a round's: the keys that
        // wait for a block another asked for read it again if it is gone.
        let mut small = Cache::new(8);
        let (rows, rounds) = look(&mut lookup, &tree, &manifest, &disk, &mut small, &keys);
        println!(
            "with 8 blocks cached: {} submissions, {} reads",
            rounds.len(),
            rounds.iter().sum::<usize>()
        );
        assert_eq!(rows, found);
    }

    /// A checkpoint between two rounds: the step says `Expired`, reads
    /// handed back late are dropped, and the lookup started again is right.
    #[test]
    fn a_checkpoint_between_rounds_expires_the_lookup() {
        let rows = if cfg!(miri) { 10 } else { 200 };
        let (tree, mut set, mut manifest, disk) = levels(Layout::Row, rows, 30);
        let keys: Vec<Vec<u8>> = (0..rows).step_by(3).map(|n| key(7 * n + n % 7)).collect();
        let mut cache = Cache::new(64);
        let mut lookup = Lookup::new(&tree, keys.len(), 8);
        lookup.start(&manifest);
        keys.iter().for_each(|k| lookup.add(&tree, &manifest, k));
        let reads = loop {
            match lookup.step(&manifest, &mut cache) {
                Step::Read(reads) => break reads.to_vec(),
                Step::Busy => continue,
                step => panic!("a cold cache reads: {step:?}"),
            }
        };
        manifest.checkpoint(&mut set).unwrap();
        for (j, &(reference, _)) in reads.iter().enumerate() {
            lookup.read(&manifest, j, &block(&disk, reference), &mut cache);
            assert!(cache.get(reference).is_none(), "a late read is dropped");
        }
        assert_eq!(lookup.step(&manifest, &mut cache), Step::Expired);
        assert_eq!(lookup.step(&manifest, &mut cache), Step::Expired);
        let (found, _) = look(&mut lookup, &tree, &manifest, &disk, &mut cache, &keys);
        for (k, row) in keys.iter().zip(found) {
            let n = u64::from_be_bytes(k[..].try_into().unwrap()) / 7;
            let v = vec![(n % 7) as u8 ^ n as u8; 30];
            let mut expected = Vec::new();
            tree.schema()
                .table_row(&[Some(&v), Some(&v), Some(&v)], &mut expected);
            assert_eq!(row, Some(expected), "key {k:?}");
        }
    }
}
