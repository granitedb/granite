//! `granite inspect`: looks inside a data file (document 01) when something
//! has gone wrong, on a file that may belong to a running or crashed
//! replica.
//!
//! The tool opens the file read-only and has no write path to it (the
//! [`disk::Disk`] it reads through stops the process on a write). It reads
//! every structure with the storage and LSM crates' own decode and verify
//! functions, so a format change reaches it without an edit here: the
//! superblock with `superblock::open`, the log with `wal::recovery`, blocks
//! with `grid::Grid` against their references, the free set with
//! `FreeSet::try_decode`, the manifest with `manifest::Loader`'s
//! `try_decode` and `try_finish` and parts with `columnar::part`'s
//! `Header::decode`, `entry`, `chunk` and `rows`: the fallible forms of the
//! decoders, so that a block whose checksum holds but whose content a
//! writer's bug made wrong is a finding.
//! A damaged structure is reported, never a reason to stop: the tool shows
//! what the rest of the file still holds.
//!
//! Subcommands, each `granite inspect <subcommand> [--json] <path>`:
//!
//! - `superblock`: the record open chooses and which copies hold it.
//! - `wal`: the head, whether it is uncertain, every slot that is not
//!   missing with its class (document 01, WAL recovery), and the repairs.
//! - `manifest`: the log's blocks, the parts per tree and level, each part,
//!   and what the walk of the checkpoint found.
//! - `part <header address>`: a part of the part format (document 01
//!   section 4): its header, its blocks with their kind, its key index (the
//!   first key of each key chunk), the statistics of its chunks per
//!   sequence (the keys, then each group), and how many rows lie in the
//!   part's manifest range, which a part installed clipped narrows
//!   (Relocatable parts). A header of another format, such as the minimal
//!   part trees wrote before version 5, is refused as damage.
//! - `block <address>`: who names the block, and its verification against
//!   that reference; or, for a block nothing names, whether it is zero or a
//!   whole block left by an earlier write.
//! - `free-set`: the chain, the grid it covers, and the acquired ranges.
//! - `verify`: checks every checksum in the file and that every byte no
//!   structure owns is zero or part of a whole block, and lists each finding
//!   with its zone, its address (copy, slot or block), its offset and the
//!   owner of the bytes. A finding is `damage` (a structure fails a check)
//!   or a `notice` (what a crash leaves, or bytes nothing owns). Exits 1 if
//!   it found damage.
//!
//! The session table and the pending-transaction tables are not shown: no
//! file holds them yet.
//!
//! # Output, version 1
//!
//! Text by default, JSON with `--json`; both render the same tree. Its first
//! two fields are `output_version` ([`OUTPUT_VERSION`]) and `command`; a
//! change to any field's name or meaning takes the next version. Checksums,
//! keys and other bytes are hexadecimal strings; text writes a map as
//! `key: value` lines and a list as `- ` items, nested by two spaces, and
//! `none` for JSON's `null`.

mod disk;
mod output;
#[cfg(test)]
mod sample;

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;
use std::process::ExitCode;

use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header};
use granite_columnar::codec::Kind;
use granite_columnar::part::{CONTENT_SIZE, Header as PartHeader, Schema};
use granite_io::Zone;
use granite_io::message_pool::{Message, MessagePool};
use granite_lsm::manifest::{Loader, Manifest, Part};
use granite_storage::free_set::FreeSet;
use granite_storage::grid::{self, BLOCK_SIZE, BlockType, Event, Grid, HEADER_SIZE, ReadError};
use granite_storage::growth::GridSize;
use granite_storage::layout::Extent;
use granite_storage::superblock::{self, Identity, OpenError, Opened, Reference};
use granite_storage::wal::recovery::{Recovery, Repair, Slot};

use disk::{Disk, FileSource, Source};
use output::{Value, bytes, checksum};

/// The version of the output, text and JSON.
pub const OUTPUT_VERSION: u64 = 1;

const SLOTS: u64 = FORMAT.wal_slot_count;
const HEADER: usize = FORMAT.header_size as usize;
const COPY: u64 = FORMAT.superblock_copy_size;
const GRID_TAG: u64 = 1 << 40;

/// `granite inspect`, with the arguments after it.
pub fn main(args: &[String]) -> ExitCode {
    let usage = || {
        eprintln!(
            "granite inspect: expected <superblock|wal|manifest|free-set|verify> [--json] <path>, \
             or <part|block> [--json] <path> <address>"
        );
        ExitCode::from(2)
    };
    let Some((command, rest)) = args.split_first() else {
        return usage();
    };
    let json = rest.first().is_some_and(|a| a == "--json");
    let rest = &rest[usize::from(json)..];
    let (path, address) = match (command.as_str(), rest) {
        ("superblock" | "wal" | "manifest" | "free-set" | "verify", [path]) => (path, None),
        ("part" | "block", [path, address]) => match address.parse::<u64>() {
            Ok(address) => (path, Some(address)),
            Err(_) => return usage(),
        },
        _ => return usage(),
    };
    let source = match FileSource::open(Path::new(path)) {
        Ok(source) => source,
        Err(error) => {
            eprintln!("granite inspect: {path}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (value, ok) = run(&source, command, address);
    print!(
        "{}",
        if json {
            output::json(&value)
        } else {
            output::text(&value)
        }
    );
    if ok {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// The output of `command` on `source`, and whether it succeeded: a verify
/// that found no damage, a part or block that was found.
fn run(source: &dyn Source, command: &str, address: Option<u64>) -> (Value, bool) {
    let mut fields = vec![
        ("output_version", OUTPUT_VERSION.into()),
        ("command", command.into()),
    ];
    let (field, value, ok) = match layout(source) {
        Err(problem) => ("file", problem.into(), false),
        Ok(zones) => {
            let mut file = File::new(source, zones);
            match (command, address) {
                ("superblock", _) => ("superblock", file.superblock_value(), true),
                ("wal", _) => ("wal", file.wal().value(), true),
                ("manifest", _) => ("manifest", file.manifest_value(), true),
                ("free-set", _) => ("free_set", file.free_set_value(), true),
                ("part", Some(address)) => {
                    let (value, ok) = file.part_value(address);
                    ("part", value, ok)
                }
                ("block", Some(address)) => {
                    let (value, ok) = file.block_value(address);
                    ("block", value, ok)
                }
                ("verify", _) => {
                    let findings = file.verify();
                    let ok = findings.iter().all(|f| !f.damage);
                    ("verify", file.verify_value(&findings), ok)
                }
                _ => unreachable!("arguments checked by main"),
            }
        }
    };
    fields.push((field, value));
    (Value::Map(fields), ok)
}

/// The zones of the file, or why it holds none.
fn layout(source: &dyn Source) -> Result<[Extent; 4], String> {
    disk::layout(source.len())
        .map(|(zones, _)| zones)
        .ok_or_else(|| {
            format!(
                "{} bytes, shorter than the fixed zones of a data file",
                source.len()
            )
        })
}

/// What was found at a place in the file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Finding {
    /// `superblock`, `wal-headers`, `wal-prepares`, `grid` or `file`.
    pub zone: &'static str,
    /// The superblock copy, the WAL slot or the grid block.
    pub address: u64,
    /// The offset in the file of the copy, entry, slot or block; none for
    /// a block no offset can hold.
    pub offset: Option<u64>,
    /// What the bytes belong to.
    pub owner: String,
    /// Damage to a structure, or a notice: what a crash leaves, or bytes
    /// that nothing owns.
    pub damage: bool,
    pub problem: String,
}

/// Why a block of the grid could not be read against its reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Problem {
    /// The address lies beyond the file's grid.
    Outside,
    Read(ReadError),
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(match self {
            Problem::Outside => "beyond the end of the file's grid",
            Problem::Read(ReadError::Io(_)) => "the device failed the read",
            Problem::Read(ReadError::Checksum) => {
                "does not match its own checksum: bit rot or a torn write"
            }
            Problem::Read(ReadError::Mismatch) => {
                "a valid block, but not the one referenced: a lost or misdirected write"
            }
            Problem::Read(ReadError::Address) => {
                "the block referenced, but written for another address"
            }
            Problem::Read(ReadError::Type) => "the block referenced, but of another type",
        })
    }
}

/// What a block of the grid belongs to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Owner {
    /// Block `index` of the manifest's log, the newest first.
    Manifest(usize),
    /// Block `index` of the free set's chain, from the superblock's.
    FreeSet(usize),
    ClientSessions,
    /// The header of the part whose header is at `part`.
    PartHeader {
        tree: u32,
        level: u8,
        part: u64,
    },
    /// Block `index` of that part, from 0, which the header lists.
    PartData {
        tree: u32,
        level: u8,
        part: u64,
        index: usize,
    },
}

impl fmt::Display for Owner {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match *self {
            Owner::Manifest(i) => write!(f, "manifest log block {i} (0 is the newest)"),
            Owner::FreeSet(i) => write!(f, "free set block {i}"),
            Owner::ClientSessions => f.write_str("client session table"),
            Owner::PartHeader { tree, level, part } => {
                write!(f, "header of part {part} (tree {tree}, level {level})")
            }
            Owner::PartData {
                tree,
                level,
                part,
                index,
            } => write!(
                f,
                "block {index} of part {part} (tree {tree}, level {level})"
            ),
        }
    }
}

/// A block a structure names.
struct Owned {
    owner: Owner,
    reference: Reference,
    kind: BlockType,
    /// Its read against the reference, once done.
    checked: Option<Result<(), Problem>>,
}

/// What the header ring or a prepare slot starts with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Entry {
    Zeros,
    Prepare {
        op: u64,
        size: u32,
        checksum: u128,
    },
    /// Neither zeros nor a valid prepare header.
    Damaged,
}

impl Entry {
    fn of(bytes: Option<&[u8]>) -> Entry {
        let Some(bytes) = bytes else {
            return Entry::Damaged;
        };
        if *bytes == [0; HEADER] {
            return Entry::Zeros;
        }
        match Header::decode(bytes) {
            Ok(h) if h.command() == Some(Command::Prepare) => Entry::Prepare {
                op: h.op.get(),
                size: h.size.get(),
                checksum: h.checksum.get(),
            },
            _ => Entry::Damaged,
        }
    }

    fn op(&self) -> Option<u64> {
        match *self {
            Entry::Prepare { op, .. } => Some(op),
            _ => None,
        }
    }

    fn value(&self) -> Value {
        match *self {
            Entry::Zeros => "zeros".into(),
            Entry::Damaged => "damaged".into(),
            Entry::Prepare { op, size, checksum } => Value::Map(vec![
                ("op", op.into()),
                ("size", size.into()),
                ("checksum", output::checksum(checksum)),
            ]),
        }
    }
}

/// The log as recovery classifies it.
struct WalView {
    head: u64,
    head_checksum: Option<u128>,
    uncertain: bool,
    /// Each slot's class, header ring entry and prepare header.
    slots: Vec<(Slot, Entry, Entry)>,
    repairs: Vec<Repair>,
}

impl WalView {
    /// The op that `slot` holds: the highest up to the head that maps to it.
    fn op(&self, slot: u64) -> Option<u64> {
        self.head
            .checked_sub((self.head % SLOTS + SLOTS - slot) % SLOTS)
            .filter(|&op| op >= 1)
    }

    fn value(&self) -> Value {
        let class = |c: Slot| match c {
            Slot::Clean => "clean",
            Slot::Torn => "torn",
            Slot::Corrupt => "corrupt",
            Slot::Missing => "missing",
        };
        let count = |c: Slot| self.slots.iter().filter(|s| s.0 == c).count();
        let slots = (0..SLOTS)
            .zip(&self.slots)
            .filter(|(_, s)| s.0 != Slot::Missing)
            .map(|(slot, &(c, ring, prepare))| {
                Value::Map(vec![
                    ("slot", slot.into()),
                    ("class", class(c).into()),
                    ("op", self.op(slot).into()),
                    ("header_ring", ring.value()),
                    ("prepare", prepare.value()),
                ])
            })
            .collect();
        Value::Map(vec![
            ("slots", SLOTS.into()),
            ("head", self.head.into()),
            ("head_checksum", self.head_checksum.map(checksum).into()),
            ("head_uncertain", self.uncertain.into()),
            (
                "classes",
                Value::Map(
                    [Slot::Clean, Slot::Torn, Slot::Corrupt, Slot::Missing]
                        .map(|c| (class(c), count(c).into()))
                        .to_vec(),
                ),
            ),
            ("not_missing", Value::List(slots)),
            (
                "repairs",
                Value::List(
                    self.repairs
                        .iter()
                        .map(|r| {
                            Value::Map(vec![
                                ("op", r.op.into()),
                                ("checksum", r.checksum.map(checksum).into()),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }
}

/// A part the manifest names, and its header's data blocks once read.
struct PartView {
    part: Part,
    /// Its header, if it decodes.
    data: Option<PartHeader>,
}

/// The structures the superblock's checkpoint names, as far as they read.
#[derive(Default)]
struct Walk {
    owners: BTreeMap<u64, Owned>,
    /// Read failures and blocks named twice, found on the way.
    findings: Vec<Finding>,
    /// Every structure read: the owners are every block the checkpoint names.
    complete: bool,
    set: Option<FreeSet>,
    chain: Vec<u64>,
    manifest: Option<Manifest>,
    parts: Vec<PartView>,
}

/// A data file opened for inspection.
struct File<'a> {
    disk: Disk<'a>,
    grid: Grid,
    pool: MessagePool,
}

impl<'a> File<'a> {
    fn new(source: &'a dyn Source, zones: [Extent; 4]) -> File<'a> {
        File {
            disk: Disk::new(source, zones),
            grid: Grid::new(GRID_TAG, 1),
            // Recovery reads with every buffer it can take.
            pool: MessagePool::new(4),
        }
    }

    fn source(&self) -> &'a dyn Source {
        self.disk.source()
    }

    /// Blocks in the file's grid.
    fn blocks(&self) -> u64 {
        self.disk.zone(Zone::Grid).size / FORMAT.grid_block_size
    }

    /// The offset in the file of the block at `address`, 1 or more, or
    /// `None` for an address no offset can hold, as a damaged reference may
    /// name.
    fn block_offset(&self, address: u64) -> Option<u64> {
        let from = address
            .checked_sub(1)?
            .checked_mul(FORMAT.grid_block_size)?;
        from.checked_add(self.disk.zone(Zone::Grid).offset)
    }

    /// [`File::block_offset`] of a block of the file's grid.
    fn grid_offset(&self, address: u64) -> u64 {
        assert!((1..=self.blocks()).contains(&address));
        self.block_offset(address).expect("a block of the grid")
    }

    /// A finding at `address` of `zone`.
    fn finding(
        &self,
        zone: Zone,
        address: u64,
        owner: String,
        damage: bool,
        problem: String,
    ) -> Finding {
        let base = self.disk.zone(zone).offset;
        let (name, offset) = match zone {
            Zone::Superblock => ("superblock", Some(base + address * COPY)),
            Zone::WalHeaders => ("wal-headers", Some(base + address * FORMAT.header_size)),
            Zone::WalPrepares => (
                "wal-prepares",
                Some(base + address * FORMAT.message_size_max),
            ),
            Zone::Grid => ("grid", self.block_offset(address)),
        };
        Finding {
            zone: name,
            address,
            offset,
            owner,
            damage,
            problem,
        }
    }

    /// The superblock open chooses. The tool does not know whose file it
    /// is: each identity check names the stored value, which the next
    /// attempt takes.
    fn superblock(&self) -> Result<Opened, String> {
        let zone = self.disk.zone(Zone::Superblock);
        let mut bytes = vec![0; zone.size as usize];
        if let Err(error) = self.source().read(zone.offset, &mut bytes) {
            return Err(format!("unreadable: {error}"));
        }
        let mut identity = Identity {
            cluster: 0,
            group: 0,
            replica: 0,
        };
        // The cluster, group and replica checks come last, each learnt once.
        for _ in 0..4 {
            match superblock::open(&bytes, identity) {
                Err(OpenError::Cluster { stored }) => identity.cluster = stored,
                Err(OpenError::Group { stored }) => identity.group = stored,
                Err(OpenError::Replica { stored }) => identity.replica = stored,
                other => return other.map_err(|e| format!("{e:?}")),
            }
        }
        unreachable!("each identity field is learnt once");
    }

    fn superblock_value(&self) -> Value {
        let opened = match self.superblock() {
            Ok(opened) => opened,
            Err(error) => return Value::Map(vec![("refused", error.into())]),
        };
        let r = &opened.record;
        let reference = |r: Reference| {
            Value::Map(vec![
                ("address", r.address.into()),
                ("checksum", checksum(r.checksum)),
            ])
        };
        let copies = opened
            .stale
            .iter()
            .enumerate()
            .map(|(i, &stale)| {
                Value::Map(vec![
                    ("copy", i.into()),
                    ("offset", (i as u64 * COPY).into()),
                    ("holds_record", (!stale).into()),
                ])
            })
            .collect();
        Value::Map(vec![
            (
                "record",
                Value::Map(vec![
                    ("cluster", checksum(r.identity.cluster)),
                    ("group", r.identity.group.into()),
                    ("replica", r.identity.replica.into()),
                    ("version", superblock::VERSION.into()),
                    ("sequence", r.sequence.into()),
                    ("view", r.vsr.view.into()),
                    ("log_view", r.vsr.log_view.into()),
                    ("commit_op", r.vsr.commit_op.into()),
                    ("checkpoint_op", r.vsr.checkpoint_op.into()),
                    ("manifest", reference(r.checkpoint.manifest)),
                    ("free_set", reference(r.checkpoint.free_set)),
                    ("client_sessions", reference(r.checkpoint.client_sessions)),
                    ("headers", r.vsr.headers.len().into()),
                ]),
            ),
            ("copies", Value::List(copies)),
        ])
    }

    /// Recovers the log, read-only, and reads each slot's entries.
    fn wal(&mut self) -> WalView {
        let mut recovery = Recovery::new(0);
        recovery.pump(&mut self.disk, &self.pool);
        while !recovery.done() {
            let completion = self.disk.poll();
            recovery.complete(&mut self.disk, &self.pool, completion);
        }
        let source = self.source();
        let headers = self.disk.zone(Zone::WalHeaders);
        let mut ring = vec![0; headers.size as usize];
        let ring_ok = source.read(headers.offset, &mut ring).is_ok();
        let prepares = self.disk.zone(Zone::WalPrepares);
        let slots = (0..SLOTS)
            .map(|slot| {
                let entry = &ring[slot as usize * HEADER..][..HEADER];
                let mut first = [0; HEADER];
                let offset = prepares.offset + slot * FORMAT.message_size_max;
                let read = source.read(offset, &mut first).is_ok();
                (
                    recovery.slot(slot),
                    Entry::of(ring_ok.then_some(entry)),
                    Entry::of(read.then_some(&first[..])),
                )
            })
            .collect();
        WalView {
            head: recovery.head(),
            head_checksum: recovery.head_checksum(),
            uncertain: recovery.uncertain(),
            slots,
            repairs: recovery.repairs().collect(),
        }
    }

    /// Reads the block `reference` names, of `kind`, through the grid.
    fn read(&mut self, reference: Reference, kind: BlockType) -> Result<Message, Problem> {
        if !(1..=self.blocks()).contains(&reference.address) {
            return Err(Problem::Outside);
        }
        let buffer = self.pool.acquire().expect("a free buffer");
        self.grid
            .read(&mut self.disk, reference, kind, buffer)
            .expect("the grid's one operation is free");
        let completion = self.disk.poll();
        let Event::Read { result, .. } = self.grid.complete(completion) else {
            unreachable!("a read completes as a read");
        };
        result.map_err(Problem::Read)
    }

    /// Names `reference` as `owner`'s and reads it if `read`; the content
    /// after the block header, or `None` if it failed, which is a finding.
    fn own(
        &mut self,
        walk: &mut Walk,
        reference: Reference,
        kind: BlockType,
        owner: Owner,
        read: bool,
    ) -> Option<Message> {
        if let Some(other) = walk.owners.get(&reference.address) {
            let problem = format!("also named by {}", other.owner);
            walk.findings.push(self.finding(
                Zone::Grid,
                reference.address,
                owner.to_string(),
                true,
                problem,
            ));
            walk.complete = false;
            return None;
        }
        let result = read.then(|| self.read(reference, kind));
        walk.owners.insert(
            reference.address,
            Owned {
                owner,
                reference,
                kind,
                checked: result
                    .as_ref()
                    .map(|r| r.as_ref().map(drop).map_err(|&p| p)),
            },
        );
        match result? {
            Ok(block) => Some(block),
            Err(problem) => {
                walk.findings.push(self.finding(
                    Zone::Grid,
                    reference.address,
                    owner.to_string(),
                    true,
                    problem.to_string(),
                ));
                walk.complete = false;
                None
            }
        }
    }

    /// Reads the structures the checkpoint names: the free set's chain, the
    /// manifest's log and the part headers; names the data blocks and the
    /// client session table without reading them.
    fn walk(&mut self, checkpoint: &superblock::Checkpoint) -> Walk {
        let mut walk = Walk {
            complete: true,
            ..Walk::default()
        };
        let limit = self.disk.zone(Zone::Grid).size;
        let mut set = FreeSet::new(GridSize::new(0, limit));
        let mut next = checkpoint.free_set;
        let mut chained = true;
        while next.address != 0 {
            let owner = Owner::FreeSet(walk.chain.len());
            let Some(block) = self.own(&mut walk, next, BlockType::FreeSet, owner, true) else {
                chained = false;
                break;
            };
            walk.chain.push(next.address);
            match set.try_decode(next.address, &block.bytes()[HEADER_SIZE..BLOCK_SIZE]) {
                Ok(reference) => next = reference,
                Err(problem) => {
                    self.malformed(&mut walk, next.address, owner.to_string(), problem);
                    chained = false;
                    break;
                }
            }
        }
        if chained {
            walk.set = Some(set);
        }

        let mut loader = Loader::new(checkpoint.manifest);
        let mut loaded = true;
        let mut index = 0;
        while let Some(reference) = loader.next() {
            let owner = Owner::Manifest(index);
            let Some(block) = self.own(&mut walk, reference, BlockType::Manifest, owner, true)
            else {
                loaded = false;
                break;
            };
            if let Err(problem) = loader.try_decode(&block.bytes()[HEADER_SIZE..BLOCK_SIZE]) {
                self.malformed(&mut walk, reference.address, owner.to_string(), problem);
                loaded = false;
                break;
            }
            index += 1;
        }
        if loaded {
            match loader.try_finish(usize::MAX) {
                Ok(manifest) => walk.manifest = Some(manifest),
                Err(problem) => {
                    let (root, owner) = (checkpoint.manifest.address, "manifest log".to_string());
                    self.malformed(&mut walk, root, owner, problem);
                }
            }
        }

        if checkpoint.client_sessions.address != 0 {
            let kind = BlockType::ClientSessions;
            let owner = Owner::ClientSessions;
            self.own(&mut walk, checkpoint.client_sessions, kind, owner, false);
        }

        let parts: Vec<Part> = walk
            .manifest
            .iter()
            .flat_map(|m| m.parts().cloned())
            .collect();
        for p in parts {
            let (tree, level, at) = (p.tree, p.level, p.header.address);
            let owner = Owner::PartHeader {
                tree,
                level,
                part: at,
            };
            let header = self.own(&mut walk, p.header, BlockType::PartHeader, owner, true);
            let data = header.and_then(|block| {
                match PartHeader::decode(&block.bytes()[HEADER_SIZE..BLOCK_SIZE]) {
                    Ok(header) => Some(header),
                    Err(problem) => {
                        self.malformed(&mut walk, at, owner.to_string(), format!("{problem:?}"));
                        None
                    }
                }
            });
            for (index, &reference) in data.iter().flat_map(|h| &h.blocks).enumerate() {
                let owner = Owner::PartData {
                    tree,
                    level,
                    part: at,
                    index,
                };
                self.own(&mut walk, reference, BlockType::PartData, owner, false);
            }
            walk.parts.push(PartView { part: p, data });
        }
        walk
    }

    /// Reports the block at `address`, which matches its reference, as
    /// holding what its decoder refuses: a writer's bug, since the checksum
    /// holds.
    fn malformed(&self, walk: &mut Walk, address: u64, owner: String, problem: String) {
        let problem = format!("matches its checksum, but does not decode: {problem}");
        walk.findings
            .push(self.finding(Zone::Grid, address, owner, true, problem));
        walk.complete = false;
    }

    /// The walk of the checkpoint the superblock names, or why there is none.
    fn checkpoint(&mut self) -> Result<Walk, String> {
        let opened = self.superblock().map_err(|e| format!("superblock: {e}"))?;
        Ok(self.walk(&opened.record.checkpoint))
    }

    /// Reads an owned block that has not been read, and returns its result.
    fn check(&mut self, walk: &mut Walk, address: u64) -> Result<(), Problem> {
        let owned = &walk.owners[&address];
        if let Some(checked) = owned.checked {
            return checked;
        }
        let checked = self.read(owned.reference, owned.kind).map(|_| ());
        walk.owners.get_mut(&address).expect("owned").checked = Some(checked);
        checked
    }

    fn manifest_value(&mut self) -> Value {
        let walk = match self.checkpoint() {
            Ok(walk) => walk,
            Err(error) => return Value::Map(vec![("refused", error.into())]),
        };
        let mut log: Vec<(&u64, &Owned)> = walk
            .owners
            .iter()
            .filter(|(_, o)| matches!(o.owner, Owner::Manifest(_)))
            .collect();
        log.sort_by_key(|(_, o)| match o.owner {
            Owner::Manifest(i) => i,
            _ => unreachable!("filtered"),
        });
        let log_value = Value::List(
            log.iter()
                .map(|&(&a, o)| {
                    Value::Map(vec![
                        ("address", a.into()),
                        ("checksum", checksum(o.reference.checksum)),
                    ])
                })
                .collect(),
        );
        let Some(manifest) = &walk.manifest else {
            return Value::Map(vec![
                ("log_newest_first", log_value),
                ("findings", findings_value(&walk.findings)),
            ]);
        };
        let mut levels: BTreeMap<(u32, u8), u64> = BTreeMap::new();
        for p in manifest.parts() {
            *levels.entry((p.tree, p.level)).or_default() += 1;
        }
        Value::Map(vec![
            ("log_newest_first", log_value),
            ("parts", manifest.len().into()),
            (
                "levels",
                Value::List(
                    levels
                        .iter()
                        .map(|(&(tree, level), &n)| {
                            Value::Map(vec![
                                ("tree", tree.into()),
                                ("level", level.into()),
                                ("parts", n.into()),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "part_list",
                Value::List(manifest.parts().map(part_value).collect()),
            ),
            ("findings", findings_value(&walk.findings)),
        ])
    }

    fn free_set_value(&mut self) -> Value {
        let walk = match self.checkpoint() {
            Ok(walk) => walk,
            Err(error) => return Value::Map(vec![("refused", error.into())]),
        };
        let chain = Value::List(walk.chain.iter().map(|&a| a.into()).collect());
        let Some(set) = &walk.set else {
            return Value::Map(vec![
                ("chain", chain),
                ("findings", findings_value(&walk.findings)),
            ]);
        };
        let blocks = set.grid().blocks();
        let mut ranges = Vec::new();
        let mut first = None;
        for address in 1..=blocks + 1 {
            let acquired = address <= blocks && set.is_acquired(address);
            match (acquired, first) {
                (true, None) => first = Some(address),
                (false, Some(f)) => {
                    ranges.push(Value::Map(vec![
                        ("first", f.into()),
                        ("last", (address - 1).into()),
                    ]));
                    first = None;
                }
                _ => {}
            }
        }
        Value::Map(vec![
            ("chain", chain),
            ("grid_blocks", blocks.into()),
            ("file_grid_blocks", self.blocks().into()),
            ("free", set.free().into()),
            ("acquired", (blocks - set.free()).into()),
            ("acquired_ranges", Value::List(ranges)),
        ])
    }

    fn part_value(&mut self, address: u64) -> (Value, bool) {
        let walk = match self.checkpoint() {
            Ok(walk) => walk,
            Err(error) => return (Value::Map(vec![("refused", error.into())]), false),
        };
        let Some(i) = walk
            .parts
            .iter()
            .position(|p| p.part.header.address == address)
        else {
            let problem = format!("no part of the manifest has its header at block {address}");
            return (
                Value::Map(vec![
                    ("refused", problem.into()),
                    ("findings", findings_value(&walk.findings)),
                ]),
                false,
            );
        };
        let PartView { part: p, data } = &walk.parts[i];
        // The format only of a header that decodes as it.
        let Some(h) = data.clone() else {
            let fields = vec![
                ("manifest_entry", part_value(p)),
                ("findings", findings_value(&walk.findings)),
            ];
            return (Value::Map(fields), false);
        };
        let mut fields = vec![
            (
                "format",
                "part format version 5 (document 01 section 4)".into(),
            ),
            ("manifest_entry", part_value(p)),
        ];
        fields.extend([
            ("schema", schema_value(&h.schema)),
            ("level", h.level.into()),
            ("rows", h.rows.into()),
            ("timestamp_min", h.ts_min.into()),
            ("timestamp_max", h.ts_max.into()),
            ("key_min", bytes(&h.key_min)),
            ("key_max", bytes(&h.key_max)),
            (
                "column_bytes",
                Value::List(h.bytes.iter().map(|&b| b.into()).collect()),
            ),
        ]);
        let mut ok = true;
        let mut list = Vec::new();
        let mut contents = Vec::new();
        for (index, &reference) in h.blocks.iter().enumerate() {
            let mut entry = vec![
                ("index", index.into()),
                ("kind", block_kind(&h, index).into()),
                ("address", reference.address.into()),
                ("checksum", checksum(reference.checksum)),
            ];
            match self.read(reference, BlockType::PartData) {
                Err(problem) => {
                    ok = false;
                    entry.push(("problem", problem.to_string().into()));
                }
                Ok(block) => contents.push(block.bytes()[HEADER_SIZE..BLOCK_SIZE].to_vec()),
            }
            list.push(Value::Map(entry));
        }
        fields.push(("blocks", Value::List(list)));
        if contents.len() != h.blocks.len() {
            return (Value::Map(fields), false);
        }
        let contents: Vec<&[u8]> = contents.iter().map(Vec::as_slice).collect();
        match key_index(&h, &contents) {
            Ok(firsts) => fields.push((
                "key_index",
                Value::List(firsts.iter().map(|k| bytes(k)).collect()),
            )),
            Err(problem) => {
                ok = false;
                fields.push(("key_index", Value::Map(vec![("problem", problem.into())])));
            }
        }
        let mut sequences = Vec::new();
        for s in 0..=h.schema.groups.len() {
            let mut entry = vec![(
                "columns",
                match s {
                    0 => "keys".into(),
                    _ => Value::List(
                        h.schema.groups[s - 1]
                            .iter()
                            .map(|&c| u32::from(c).into())
                            .collect(),
                    ),
                },
            )];
            match chunk_stats(&h, &contents, s) {
                Ok(stats) => entry.extend(stats),
                Err(problem) => {
                    ok = false;
                    entry.push(("problem", format!("{problem:?}").into()));
                }
            }
            sequences.push(Value::Map(entry));
        }
        fields.push(("chunks", Value::List(sequences)));
        match h.rows(&contents, &[]) {
            Ok(rows) => {
                // A part installed clipped shows only the rows in its manifest range.
                let shown = p.key_min.as_slice()..=p.key_max.as_slice();
                let visible = rows.iter().filter(|(k, _)| shown.contains(&k.as_slice()));
                fields.push(("rows_in_manifest_range", visible.count().into()));
            }
            Err(problem) => {
                ok = false;
                fields.push(("rows_problem", format!("{problem:?}").into()));
            }
        }
        (Value::Map(fields), ok)
    }

    fn block_value(&mut self, address: u64) -> (Value, bool) {
        if !(1..=self.blocks()).contains(&address) {
            let problem = format!("the file's grid holds blocks 1 to {}", self.blocks());
            return (Value::Map(vec![("refused", problem.into())]), false);
        }
        let mut fields = vec![
            ("address", address.into()),
            ("offset", self.grid_offset(address).into()),
        ];
        let mut walk = match self.checkpoint() {
            Ok(walk) => walk,
            Err(error) => {
                fields.push(("owners_unknown", error.into()));
                Walk::default()
            }
        };
        let acquired = walk
            .set
            .as_ref()
            .filter(|s| address <= s.grid().blocks())
            .map(|s| s.is_acquired(address));
        fields.push(("acquired_in_free_set", acquired.into()));
        let ok = match walk
            .owners
            .get(&address)
            .map(|o| (o.owner, o.reference, o.kind))
        {
            Some((owner, reference, kind)) => {
                fields.push(("owner", owner.to_string().into()));
                fields.push(("type", (kind as u8).into()));
                fields.push(("expected_checksum", checksum(reference.checksum)));
                let checked = self.check(&mut walk, address);
                let verdict = checked.map_or_else(|p| p.to_string(), |()| "ok".to_string());
                fields.push(("verification", verdict.into()));
                checked.is_ok()
            }
            None => {
                fields.push(("owner", Value::None));
                let state = match self.unowned(address) {
                    Ok(state) => state,
                    Err(error) => format!("unreadable: {error}"),
                };
                fields.push(("content", state.into()));
                true
            }
        };
        (Value::Map(fields), ok)
    }

    /// What a block nothing names holds: zeros, a whole block an earlier
    /// write left, or bytes that are neither.
    fn unowned(&self, address: u64) -> std::io::Result<String> {
        let offset = self.grid_offset(address);
        if self.source().zero(offset, FORMAT.grid_block_size)? {
            return Ok("zeros".to_string());
        }
        let mut block = vec![0; BLOCK_SIZE];
        self.source().read(offset, &mut block)?;
        // A block header starts with the block's own checksum (document 01,
        // Grid). Verifying as each type checks the address of every type but
        // a part's data block, which carries its part's identity instead.
        let stored = u128::from_le_bytes(block[..16].try_into().expect("16 bytes"));
        let reference = Reference {
            address,
            checksum: stored,
        };
        let kinds = [
            BlockType::Manifest,
            BlockType::FreeSet,
            BlockType::ClientSessions,
            BlockType::PartHeader,
            BlockType::PartData,
        ];
        Ok(
            if kinds
                .iter()
                .any(|&k| grid::verify(reference, k, &block).is_ok())
            {
                "a whole block left by an earlier write".to_string()
            } else {
                "bytes that are not a whole block: an interrupted write, or damage".to_string()
            },
        )
    }

    /// Every finding in the file.
    fn verify(&mut self) -> Vec<Finding> {
        let mut findings = Vec::new();
        let extra = disk::layout(self.source().len())
            .expect("a laid out file")
            .1;
        if extra > 0 {
            findings.push(Finding {
                zone: "file",
                address: 0,
                offset: Some(self.disk.zone(Zone::Grid).end()),
                owner: "nothing".to_string(),
                damage: false,
                problem: format!("{extra} bytes after the last whole growth step of the grid"),
            });
        }

        let mut walk = Walk::default();
        match self.superblock() {
            Err(error) => findings.push(self.finding(
                Zone::Superblock,
                0,
                "superblock".to_string(),
                true,
                format!("open refuses it: {error}"),
            )),
            Ok(opened) => {
                for (copy, _) in opened.stale.iter().enumerate().filter(|&(_, &s)| s) {
                    findings.push(
                        self.finding(
                            Zone::Superblock,
                            copy as u64,
                            format!("superblock copy {copy}"),
                            false,
                            "does not hold the chosen record: an interrupted update, or damage; \
                         open rewrites it"
                                .to_string(),
                        ),
                    );
                }
                walk = self.walk(&opened.record.checkpoint);
            }
        }

        let wal = self.wal();
        let prepares = self.disk.zone(Zone::WalPrepares);
        for (slot, &(class, ring, prepare)) in (0..SLOTS).zip(&wal.slots) {
            // A slot no op up to the head maps to may still hold a prepare
            // that belongs there: the head's, when its header entry is
            // damaged, or a torn append's.
            let op = wal
                .op(slot)
                .or(prepare.op().filter(|op| op % SLOTS == slot));
            let ring_owner = op.map_or("unused header entry".to_string(), |op| {
                format!("header of op {op}")
            });
            let slot_owner = op.map_or("unused slot".to_string(), |op| {
                format!("prepare of op {op}")
            });
            match class {
                Slot::Corrupt => {
                    let mut problem = "corrupt: the header ring names, or may name, a prepare \
                                       the slot does not hold whole; it needs repair"
                        .to_string();
                    if wal.uncertain && slot == (wal.head + 1) % SLOTS {
                        problem += "; the head is uncertain";
                    }
                    // The header ring names the slot's op: the prepare is at fault.
                    findings.push(if ring.op().is_some() && ring.op() == wal.op(slot) {
                        self.finding(Zone::WalPrepares, slot, slot_owner, true, problem)
                    } else {
                        self.finding(Zone::WalHeaders, slot, ring_owner, true, problem)
                    });
                }
                Slot::Torn => findings.push(
                    self.finding(
                        Zone::WalPrepares,
                        slot,
                        slot_owner,
                        false,
                        "torn: an append beyond the head that a crash interrupted; discarded"
                            .to_string(),
                    ),
                ),
                Slot::Clean | Slot::Missing => {
                    let start = match prepare {
                        Entry::Prepare { size, .. } if class == Slot::Clean => u64::from(size),
                        _ => 0,
                    };
                    let offset = prepares.offset + slot * FORMAT.message_size_max + start;
                    let len = FORMAT.message_size_max - start;
                    let problem = match self.source().zero(offset, len) {
                        Ok(true) => continue,
                        Ok(false) if class == Slot::Clean => {
                            "bytes after the prepare are not zero: left by an older, longer \
                             prepare, or damage"
                        }
                        Ok(false) => "an unused slot holds bytes: left by a torn write, or damage",
                        Err(_) => "unreadable",
                    };
                    let problem = problem.to_string();
                    findings.push(self.finding(
                        Zone::WalPrepares,
                        slot,
                        slot_owner,
                        false,
                        problem,
                    ));
                }
            }
        }

        findings.append(&mut walk.findings);
        let addresses: Vec<u64> = walk.owners.keys().copied().collect();
        // The walk read the structures and reported their failures; the
        // blocks it only named are read here.
        for address in addresses {
            if walk.owners[&address].checked.is_some() {
                continue;
            }
            if let Err(problem) = self.check(&mut walk, address) {
                let owner = walk.owners[&address].owner.to_string();
                findings.push(self.finding(Zone::Grid, address, owner, true, problem.to_string()));
            }
        }
        // Named blocks against the free set.
        let mut named_acquired = 0;
        for (&address, owned) in &walk.owners {
            let Some(set) = &walk.set else { break };
            if address <= set.grid().blocks() && set.is_acquired(address) {
                named_acquired += 1;
            } else {
                let owner = owned.owner.to_string();
                let problem = "named, but free in the free set".to_string();
                findings.push(self.finding(Zone::Grid, address, owner, true, problem));
            }
        }
        // Acquired blocks nothing names: only looked for when the counts
        // say there are some, so a sound file costs no pass over the set.
        if let Some(set) = walk.set.as_ref().filter(|_| walk.complete) {
            let blocks = set.grid().blocks();
            if blocks - set.free() > named_acquired {
                for address in 1..=blocks {
                    if set.is_acquired(address) && !walk.owners.contains_key(&address) {
                        let owner = "nothing".to_string();
                        let problem = "acquired in the free set, but nothing names it".to_string();
                        findings.push(self.finding(Zone::Grid, address, owner, true, problem));
                    }
                }
            }
        }
        // Blocks nothing names hold zeros or a whole block an earlier write
        // left; each run between named blocks is first checked as a whole.
        let mut first = 1;
        let ends = walk.owners.keys().copied().filter(|&a| a <= self.blocks());
        for named in ends.chain([self.blocks() + 1]) {
            let run = first..named;
            first = named + 1;
            if run.is_empty() {
                continue;
            }
            let len = (run.end - run.start) * FORMAT.grid_block_size;
            if self
                .source()
                .zero(self.grid_offset(run.start), len)
                .unwrap_or(false)
            {
                continue;
            }
            for address in run {
                let problem = match self.unowned(address) {
                    Ok(state) if state.starts_with("bytes") => state,
                    Ok(_) => continue,
                    Err(error) => format!("unreadable: {error}"),
                };
                let owner = "free block".to_string();
                findings.push(self.finding(Zone::Grid, address, owner, false, problem));
            }
        }
        findings
    }

    fn verify_value(&self, findings: &[Finding]) -> Value {
        Value::Map(vec![
            (
                "damage",
                findings.iter().filter(|f| f.damage).count().into(),
            ),
            (
                "notices",
                findings.iter().filter(|f| !f.damage).count().into(),
            ),
            ("findings", findings_value(findings)),
        ])
    }
}

/// A part schema's columns, each its type, and its groups.
fn schema_value(schema: &Schema) -> Value {
    let column = |t: &granite_columnar::codec::Type| {
        let kind = match t.kind {
            Kind::Fixed(w) => format!("fixed {w}"),
            Kind::Bytes(max) => format!("bytes {max}"),
            Kind::String(max) => format!("string {max}"),
        };
        Value::from(if t.nullable { kind + " nullable" } else { kind })
    };
    let group = |g: &Vec<u16>| Value::List(g.iter().map(|&c| u32::from(c).into()).collect());
    Value::Map(vec![
        ("version", schema.version.into()),
        (
            "columns",
            Value::List(schema.columns.iter().map(column).collect()),
        ),
        (
            "groups",
            Value::List(schema.groups.iter().map(group).collect()),
        ),
    ])
}

/// What block `index` of part `h` holds, by the header's counts.
fn block_kind(h: &PartHeader, index: usize) -> &'static str {
    let counts = [
        h.data_blocks,
        h.key_index_blocks,
        h.ordinal_index_blocks,
        h.filter_blocks,
    ];
    let ends = counts.iter().scan(0usize, |end, &n| {
        *end += n as usize;
        Some(*end)
    });
    let kinds = ["data", "key index", "ordinal index", "filter"];
    kinds
        .into_iter()
        .zip(ends)
        .find(|&(_, end)| index < end)
        .map_or("beyond the counts", |(kind, _)| kind)
}

/// The key index of part `h`, from its blocks' `contents`: the first key of
/// each key chunk, each a `u16` length and the key after a `u32` count per
/// block.
fn key_index(h: &PartHeader, contents: &[&[u8]]) -> Result<Vec<Vec<u8>>, String> {
    let first = h.data_blocks as usize;
    let mut firsts = Vec::new();
    for block in &contents[first..first + h.key_index_blocks as usize] {
        let take = |at: usize, n: usize| block.get(at..at + n).ok_or("past the block's end");
        let n = u32::from_le_bytes(take(0, 4)?.try_into().expect("4 bytes"));
        let mut at = 4;
        for _ in 0..n {
            let len = u16::from_le_bytes(take(at, 2)?.try_into().expect("2 bytes")) as usize;
            firsts.push(take(at + 2, len)?.to_vec());
            at += 2 + len;
        }
    }
    if firsts.len() != h.key_chunks as usize {
        return Err(format!(
            "{} first keys for {} key chunks",
            firsts.len(),
            h.key_chunks
        ));
    }
    Ok(firsts)
}

/// The chunks of sequence `s` of part `h` (the key chunks for 0, group
/// `s - 1`'s after): how many, their rows, and their bytes in all, least
/// and most, each read through its index entry and checked against it.
fn chunk_stats(
    h: &PartHeader,
    contents: &[&[u8]],
    s: usize,
) -> Result<Vec<(&'static str, Value)>, granite_columnar::part::Error> {
    let (base, count) = h.sequence(s);
    let (mut rows, mut total, mut least, mut most) = (0u64, 0u64, CONTENT_SIZE as u64, 0u64);
    for k in base..base + count {
        let entry = h.entry(k, contents[h.place(k).0])?;
        let length = h.chunk(&entry, contents[entry.block as usize])?.len() as u64;
        rows += u64::from(entry.rows);
        total += length;
        (least, most) = (least.min(length), most.max(length));
    }
    Ok(vec![
        ("chunks", count.into()),
        ("rows", rows.into()),
        ("bytes", total.into()),
        ("bytes_least", if count == 0 { 0 } else { least }.into()),
        ("bytes_most", most.into()),
    ])
}

fn part_value(p: &Part) -> Value {
    Value::Map(vec![
        ("tree", p.tree.into()),
        ("level", p.level.into()),
        ("header_address", p.header.address.into()),
        ("header_checksum", checksum(p.header.checksum)),
        ("key_min", bytes(&p.key_min)),
        ("key_max", bytes(&p.key_max)),
        ("timestamp_min", p.timestamp_min.into()),
        ("timestamp_max", p.timestamp_max.into()),
        ("size", p.size.into()),
    ])
}

fn findings_value(findings: &[Finding]) -> Value {
    Value::List(
        findings
            .iter()
            .map(|f| {
                Value::Map(vec![
                    ("zone", f.zone.into()),
                    ("address", f.address.into()),
                    ("offset", f.offset.into()),
                    ("owner", f.owner.clone().into()),
                    (
                        "severity",
                        if f.damage { "damage" } else { "notice" }.into(),
                    ),
                    ("problem", f.problem.clone().into()),
                ])
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use granite_io::memory::SplitMix64;
    use sample::Image;

    #[test]
    fn the_committed_sample_is_what_the_generator_writes() {
        let generated = sample::generate();
        if std::env::var_os("GRANITE_REGENERATE").is_some() {
            std::fs::write(sample::path(), generated.encode()).unwrap();
        }
        assert!(
            sample::committed() == generated,
            "the generator writes another sample: regenerate it and the expected outputs with \
             GRANITE_REGENERATE=1 cargo test -p granite"
        );
    }

    fn verify(image: &Image) -> Vec<Finding> {
        File::new(image, layout(image).unwrap()).verify()
    }

    /// A data file whose trees wrote the minimal parts of before part
    /// format version 5, the sample as it was then: both formats' blocks
    /// are of types 4 and 5, and every part header is refused with the
    /// format's typed error, never read as a part.
    #[test]
    fn a_file_of_minimal_parts_is_refused_with_a_typed_error() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data/minimal.sectors");
        let image = Image::decode(&std::fs::read(path).unwrap());
        let mut file = File::new(&image, layout(&image).unwrap());
        let walk = file.checkpoint().unwrap();
        assert!(!walk.parts.is_empty());
        for view in &walk.parts {
            assert!(
                view.data.is_none(),
                "part {} decodes",
                view.part.header.address
            );
            let header = view.part.header.address;
            let refused = walk.findings.iter().find(|f| f.address == header).unwrap();
            assert!(refused.damage, "{}", refused.problem);
            assert!(
                refused.problem.contains("does not decode: Version(")
                    || refused.problem.contains("does not decode: Corrupt("),
                "{}",
                refused.problem
            );
        }
        // Shown, such a part names no format.
        for header in walk.parts.iter().map(|v| v.part.header.address) {
            let (Value::Map(fields), false) = file.part_value(header) else {
                panic!("part {header} shown as sound");
            };
            assert!(
                fields.iter().all(|(name, _)| *name != "format"),
                "part {header}"
            );
        }
    }

    /// The zone, address and owner verify must name for a bit flipped at
    /// byte `byte` of the sample, and whether the finding must be damage: a
    /// flip in a block a structure names is.
    fn expected(
        file: &File,
        wal: &WalView,
        walk: &Walk,
        byte: u64,
    ) -> (&'static str, u64, String, bool) {
        let zone = |z: Zone| file.disk.zone(z);
        let at = |z: Zone, unit: u64| (byte - zone(z).offset) / unit;
        if byte < zone(Zone::WalHeaders).offset {
            let copy = at(Zone::Superblock, COPY);
            ("superblock", copy, format!("superblock copy {copy}"), false)
        } else if byte < zone(Zone::WalPrepares).offset {
            let slot = at(Zone::WalHeaders, FORMAT.header_size);
            let owner = wal
                .op(slot)
                .map_or("unused header entry".to_string(), |op| {
                    format!("header of op {op}")
                });
            ("wal-headers", slot, owner, false)
        } else if byte < zone(Zone::Grid).offset {
            let slot = at(Zone::WalPrepares, FORMAT.message_size_max);
            let owner = wal.op(slot).map_or("unused slot".to_string(), |op| {
                format!("prepare of op {op}")
            });
            ("wal-prepares", slot, owner, false)
        } else {
            let block = at(Zone::Grid, FORMAT.grid_block_size) + 1;
            let owned = walk.owners.get(&block);
            let owner = owned.map_or("free block".to_string(), |o| o.owner.to_string());
            ("grid", block, owner, owned.is_some())
        }
    }

    /// The verify gate: a single bit flipped anywhere in the file is found,
    /// with the zone, the address and the owner of the bytes. Half the
    /// positions are drawn over the whole file, which is mostly zeros, and
    /// half over the sectors that hold data.
    #[test]
    fn a_flipped_bit_anywhere_is_found_with_its_zone_address_and_owner() {
        let seed = std::env::var("GRANITE_SEED").map_or(0x0f11_9b17, |s| s.parse().unwrap());
        let positions = 10_000;
        eprintln!("seed {seed}, {positions} positions (GRANITE_SEED=<n> to run another)");
        let image = sample::committed();
        assert_eq!(verify(&image), [], "the sample is sound");
        let written: Vec<u64> = image.sectors.keys().copied().collect();
        let expected: Vec<_> = {
            let mut file = File::new(&image, layout(&image).unwrap());
            let wal = file.wal();
            let walk = file.checkpoint().unwrap();
            let mut random = SplitMix64(seed);
            (0..positions)
                .map(|i| {
                    let bit = if i % 2 == 0 {
                        random.next_u64() % (image.len * 8)
                    } else {
                        let sector = written[(random.next_u64() % written.len() as u64) as usize];
                        let bits = 8 * FORMAT.sector_size;
                        sector * bits + random.next_u64() % bits
                    };
                    (bit, expected(&file, &wal, &walk, bit / 8))
                })
                .collect()
        };
        // Each thread flips its share of the positions in its own copy.
        let threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(8);
        let share = expected.len().div_ceil(threads);
        std::thread::scope(|scope| {
            for positions in expected.chunks(share) {
                let mut image = image.clone();
                scope.spawn(move || {
                    for (bit, (zone, address, owner, damage)) in positions {
                        image.flip(*bit);
                        let findings = verify(&image);
                        image.flip(*bit);
                        assert!(
                            findings.iter().any(|f| {
                                (f.zone, f.address, &f.owner) == (*zone, *address, owner)
                                    && (f.damage || !damage)
                            }),
                            "seed {seed}: bit {bit} ({zone} {address}, {owner}, damage \
                             {damage}) gave {findings:#?}"
                        );
                    }
                });
            }
        });
        let mut zones = BTreeMap::new();
        for (_, (zone, ..)) in &expected {
            *zones.entry(*zone).or_insert(0) += 1;
        }
        eprintln!("positions by zone: {zones:?}");
    }
}
