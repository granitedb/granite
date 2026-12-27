//! `granite inspect`, run as the binary on the committed sample data file,
//! which `src/inspect/sample.rs` writes, and on a crashed copy of it.
//!
//! Each subcommand's output, text and JSON, is compared with the expected
//! output in `tests/data/inspect/`; `GRANITE_REGENERATE=1` rewrites them.

use std::fs::{File, OpenOptions};
use std::mem::offset_of;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_base::header::{Command as HeaderCommand, Header, VERSION};
use granite_io::Zone;
use granite_storage::layout::zones;

const SECTOR: usize = FORMAT.sector_size as usize;
const DATA: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/data");

/// A path in the temporary directory, removed with everything under it on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Scratch {
        let dir =
            std::env::temp_dir().join(format!("granite-inspect-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// The committed sample: its length and its sectors that are not zero.
fn sample() -> (u64, Vec<(u64, Vec<u8>)>) {
    let bytes = std::fs::read(format!("{DATA}/sample.sectors")).unwrap();
    let len = u64::from_le_bytes(bytes[..8].try_into().unwrap());
    let sectors = bytes[8..]
        .chunks(8 + SECTOR)
        .map(|r| {
            (
                u64::from_le_bytes(r[..8].try_into().unwrap()),
                r[8..].to_vec(),
            )
        })
        .collect();
    (len, sectors)
}

/// Writes the sample to `path`, a sparse file of its whole length.
fn expand(path: &Path) {
    let (len, sectors) = sample();
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .unwrap();
    file.set_len(len).unwrap();
    for (index, sector) in sectors {
        file.write_all_at(&sector, index * SECTOR as u64).unwrap();
    }
}

/// The checksum of the file at `path`, every byte of it. A chunk of zeros,
/// most of the file, counts as 0 rather than its checksum, which a debug
/// build would take seconds to compute.
fn hash(path: &Path) -> u128 {
    const CHUNK: usize = FORMAT.message_size_max as usize;
    static ZEROS: [u8; CHUNK] = [0; CHUNK];
    let file = File::open(path).unwrap();
    let len = file.metadata().unwrap().len();
    let mut sums = Vec::new();
    let mut buffer = vec![0; CHUNK];
    let mut at = 0;
    while at < len {
        let n = (len - at).min(CHUNK as u64) as usize;
        file.read_exact_at(&mut buffer[..n], at).unwrap();
        let sum = if buffer[..n] == ZEROS[..n] {
            0
        } else {
            checksum(&buffer[..n])
        };
        sums.extend_from_slice(&sum.to_le_bytes());
        at += n as u64;
    }
    checksum(&sums)
}

/// Runs `granite inspect` with `args`: its output and exit code.
fn inspect(args: &[&str]) -> (String, i32) {
    let out = Command::new(env!("CARGO_BIN_EXE_granite"))
        .arg("inspect")
        .args(args)
        .output()
        .unwrap();
    assert!(out.stderr.is_empty(), "{out:?}");
    (
        String::from_utf8(out.stdout).unwrap(),
        out.status.code().unwrap(),
    )
}

/// The first number after `field` in `json`.
fn number_after(json: &str, field: &str) -> String {
    let at = json.find(field).unwrap() + field.len();
    json[at..]
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect()
}

#[test]
fn each_subcommand_prints_its_expected_output_and_leaves_the_file_unchanged() {
    let scratch = Scratch::new("expected");
    let path = scratch.0.join("data");
    expand(&path);
    let p = path.to_str().unwrap();
    let before = hash(&path);

    let (manifest, _) = inspect(&["manifest", "--json", p]);
    let part = number_after(&manifest, "\"header_address\"");
    let log = number_after(&manifest, "\"log_newest_first\"");
    let (free_set, _) = inspect(&["free-set", "--json", p]);
    let chain = number_after(&free_set, "\"chain\"");
    let (data, _) = inspect(&["part", "--json", p, &part]);
    let data = number_after(&data[data.find("\"blocks\"").unwrap()..], "\"address\"");
    let last = (zones(FORMAT.grid_growth_step)[Zone::Grid as usize].size / FORMAT.grid_block_size)
        .to_string();
    let runs: [(&str, &[&str], i32); 11] = [
        ("superblock", &["superblock"], 0),
        ("wal", &["wal"], 0),
        ("manifest", &["manifest"], 0),
        ("free-set", &["free-set"], 0),
        ("part", &["part"], 0),
        ("block-owned", &["block"], 0),
        ("block-manifest", &["block"], 0),
        ("block-free-set", &["block"], 0),
        ("block-data", &["block"], 0),
        ("block-free", &["block"], 0),
        ("verify", &["verify"], 0),
    ];
    let regenerate = std::env::var_os("GRANITE_REGENERATE").is_some();
    let mut differ = Vec::new();
    for (name, command, code) in runs {
        let address = match name {
            "part" | "block-owned" => Some(part.as_str()),
            "block-manifest" => Some(log.as_str()),
            "block-free-set" => Some(chain.as_str()),
            "block-data" => Some(data.as_str()),
            "block-free" => Some(last.as_str()),
            _ => None,
        };
        for (json, extension) in [(false, "txt"), (true, "json")] {
            let mut args = command.to_vec();
            if json {
                args.push("--json");
            }
            args.push(p);
            args.extend(address);
            let (out, status) = inspect(&args);
            assert_eq!(status, code, "{args:?}: {out}");
            assert_eq!(hash(&path), before, "{args:?} changed the file");
            let expected = format!("{DATA}/inspect/{name}.{extension}");
            if regenerate {
                std::fs::create_dir_all(format!("{DATA}/inspect")).unwrap();
                std::fs::write(&expected, &out).unwrap();
            } else if std::fs::read_to_string(&expected).ok().as_deref() != Some(out.as_str()) {
                differ.push(format!("{expected}:\n{out}"));
            }
        }
    }
    assert!(
        differ.is_empty(),
        "outputs differ from the expected ones (GRANITE_REGENERATE=1 rewrites them):\n{}",
        differ.join("\n")
    );
}

/// A flipped bit in a part's header is damage: verify names the block and
/// its owner and exits 1.
#[test]
fn damage_makes_verify_exit_1() {
    let scratch = Scratch::new("damaged");
    let path = scratch.0.join("data");
    expand(&path);
    let p = path.to_str().unwrap();
    let (manifest, _) = inspect(&["manifest", "--json", p]);
    let part: u64 = number_after(&manifest, "\"header_address\"")
        .parse()
        .unwrap();
    let z = zones(FORMAT.grid_growth_step);
    let at = z[Zone::Grid as usize].offset + (part - 1) * FORMAT.grid_block_size + 1_000;
    let file = OpenOptions::new()
        .write(true)
        .read(true)
        .open(&path)
        .unwrap();
    let mut byte = [0];
    file.read_exact_at(&mut byte, at).unwrap();
    file.write_all_at(&[byte[0] ^ 1], at).unwrap();
    drop(file);

    let (out, code) = inspect(&["verify", p]);
    assert_eq!(code, 1, "{out}");
    assert!(out.contains("damage: 1\n"), "{out}");
    assert!(
        out.contains(&format!(
            "    - zone: grid\n      address: {part}\n      offset: {}\n      owner: header of \
             part {part} (tree 0, level 0)\n      severity: damage\n",
            at - 1_000
        )),
        "{out}"
    );
}

/// Op `op`'s prepare header and body, chained to `parent`, as the log
/// writes it, up to the end of its last sector.
fn prepare(op: u64, parent: u128, body: &[u8]) -> Vec<u8> {
    let header = FORMAT.header_size as usize;
    let size = header + body.len();
    let mut bytes = vec![0; size.next_multiple_of(SECTOR)];
    let mut put = |at: usize, field: &[u8]| bytes[at..at + field.len()].copy_from_slice(field);
    put(offset_of!(Header, command), &[HeaderCommand::Prepare as u8]);
    put(offset_of!(Header, version), &[VERSION]);
    put(offset_of!(Header, op), &op.to_le_bytes());
    put(offset_of!(Header, parent), &parent.to_le_bytes());
    put(offset_of!(Header, size), &(size as u32).to_le_bytes());
    put(
        offset_of!(Header, checksum_body),
        &checksum(body).to_le_bytes(),
    );
    put(header, body);
    let sum = checksum(&bytes[offset_of!(Header, checksum_body)..header]);
    bytes[..16].copy_from_slice(&sum.to_le_bytes());
    assert!(Header::decode(&bytes).is_ok());
    bytes
}

/// A replica that crashed during the append of the op after the head, which
/// left only the prepare's first sector, and whose superblock copy 1 is
/// damaged: every subcommand reports both and none fails.
#[test]
fn a_crashed_replica_with_a_torn_head_and_a_damaged_copy_is_reported() {
    let scratch = Scratch::new("crashed");
    let path = scratch.0.join("data");
    expand(&path);
    let p = path.to_str().unwrap();
    let (wal, _) = inspect(&["wal", "--json", p]);
    let head: u64 = number_after(&wal, "\"head\"").parse().unwrap();
    let z = zones(FORMAT.grid_growth_step);
    let file = OpenOptions::new()
        .write(true)
        .read(true)
        .open(&path)
        .unwrap();
    // The head's header checksum, the first 16 bytes of its header entry.
    let entry = z[Zone::WalHeaders as usize].offset + head * FORMAT.header_size;
    let mut parent = [0; 16];
    file.read_exact_at(&mut parent, entry).unwrap();
    let torn = prepare(head + 1, u128::from_le_bytes(parent), &[7; 5_000]);
    assert!(torn.len() > SECTOR);
    let slot = (head + 1) % FORMAT.wal_slot_count;
    let at = z[Zone::WalPrepares as usize].offset + slot * FORMAT.message_size_max;
    file.write_all_at(&torn[..SECTOR], at).unwrap();
    let copy = FORMAT.superblock_copy_size + 100;
    let mut byte = [0];
    file.read_exact_at(&mut byte, copy).unwrap();
    file.write_all_at(&[byte[0] ^ 0x10], copy).unwrap();
    drop(file);

    let (out, code) = inspect(&["superblock", p]);
    assert_eq!(code, 0, "{out}");
    assert!(
        out.contains("    - copy: 1\n      offset: 65536\n      holds_record: false\n"),
        "{out}"
    );
    assert!(out.contains(&format!("checkpoint_op: {}", 16)), "{out}");

    let (out, code) = inspect(&["wal", p]);
    assert_eq!(code, 0, "{out}");
    assert!(out.contains(&format!("head: {head}\n")), "{out}");
    assert!(out.contains("head_uncertain: false\n"), "{out}");
    assert!(
        out.contains(&format!("    - slot: {slot}\n      class: torn\n")),
        "{out}"
    );
    assert!(out.contains("repairs: []\n"), "{out}");

    let (out, code) = inspect(&["verify", p]);
    assert_eq!(code, 0, "notices only: {out}");
    assert!(out.contains("damage: 0\n"), "{out}");
    assert!(
        out.contains(
            "    - zone: superblock\n      address: 1\n      offset: 65536\n      owner: superblock copy 1\n"
        ),
        "{out}"
    );
    assert!(
        out.contains(&format!(
            "    - zone: wal-prepares\n      address: {slot}\n      offset: {at}\n      \
             owner: prepare of op {}\n      severity: notice\n      problem: torn",
            head + 1
        )),
        "{out}"
    );

    for command in [&["manifest"][..], &["free-set"]] {
        let (out, code) = inspect(&[command[0], p]);
        assert_eq!(code, 0, "{out}");
        assert!(!out.contains("refused"), "{out}");
    }
}
