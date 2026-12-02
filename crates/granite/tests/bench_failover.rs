//! `granite bench failover` run as the binary against a fake group of three
//! replicas on loopback. They answer as VSR replicas do: the primary of the
//! view replies, a backup answers with the view hint, and a dead replica
//! closes the connection. The kill and restart commands mark a replica dead
//! and alive with a file; once the primary is dead the fake moves to the
//! next view after `DELAY`.

use std::io::{Read, Write};
use std::mem::offset_of;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header, Operation, VERSION};

const HEADER: usize = FORMAT.header_size as usize;
const DELAY: Duration = Duration::from_millis(60);

/// A sealed message with no body, as a replica of view `view` sends it.
fn sealed(command: Command, view: u32, request: u32) -> Vec<u8> {
    let mut bytes = vec![0; HEADER];
    let mut put = |offset: usize, value: &[u8]| {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    };
    put(offset_of!(Header, view), &view.to_le_bytes());
    put(offset_of!(Header, request), &request.to_le_bytes());
    put(offset_of!(Header, command), &[command as u8]);
    put(offset_of!(Header, operation), &[Operation::None as u8]);
    put(offset_of!(Header, version), &[VERSION]);
    put(offset_of!(Header, size), &(HEADER as u32).to_le_bytes());
    put(
        offset_of!(Header, checksum_body),
        &checksum(&[]).to_le_bytes(),
    );
    let sum = checksum(&bytes[offset_of!(Header, checksum_body)..]);
    bytes[..16].copy_from_slice(&sum.to_le_bytes());
    assert!(Header::decode(&bytes).is_ok());
    bytes
}

fn dead(dir: &Path, replica: usize) -> bool {
    dir.join(format!("killed-{replica}")).exists()
}

/// Serves one client connection of replica `replica`.
fn serve(mut stream: TcpStream, replica: usize, view: &Mutex<u32>, dir: &Path) {
    loop {
        let mut bytes = vec![0; HEADER];
        if stream.read_exact(&mut bytes).is_err() {
            return;
        }
        let header = *Header::decode(&bytes).unwrap();
        bytes.resize(header.size.get() as usize, 0);
        stream.read_exact(&mut bytes[HEADER..]).unwrap();
        assert_eq!(header.check_body(&bytes[HEADER..]), Ok(()));
        assert_eq!(header.command(), Some(Command::Request));
        if dead(dir, replica) {
            return; // Closes the connection.
        }
        let view = *view.lock().unwrap();
        let answer = if view as usize % 3 == replica {
            sealed(Command::Reply, view, header.request.get())
        } else {
            sealed(Command::Pong, view, 0)
        };
        if stream.write_all(&answer).is_err() {
            return;
        }
    }
}

/// Starts the fake group; returns its addresses.
fn group(dir: &Path) -> String {
    let view = Arc::new(Mutex::new(0));
    let mut addresses = Vec::new();
    for replica in 0..3 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        addresses.push(listener.local_addr().unwrap().to_string());
        let (view, dir) = (view.clone(), dir.to_owned());
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (view, dir) = (view.clone(), dir.clone());
                std::thread::spawn(move || serve(stream.unwrap(), replica, &view, &dir));
            }
        });
    }
    let dir = dir.to_owned();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(Duration::from_millis(1));
            let v = *view.lock().unwrap();
            if dead(&dir, v as usize % 3) {
                std::thread::sleep(DELAY);
                *view.lock().unwrap() = v + 1;
            }
        }
    });
    addresses.join(",")
}

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("granite-bench-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn bench(args: &[&str]) -> (bool, String) {
    let output = Process::new(env!("CARGO_BIN_EXE_granite"))
        .args(["bench", "failover"])
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    (output.status.success(), stderr)
}

/// Three kills: each trial finds the primary, kills it, measures the time to
/// the first write in the next view, which includes the fake's delay, and
/// restarts it; the writer follows the hints to every new primary.
#[test]
fn three_kills_of_a_fake_group_are_measured_and_reported() {
    let dir = scratch("kills");
    let replicas = group(&dir);
    let (kill, restart) = (
        format!("touch {}/killed-{{replica}}", dir.display()),
        format!("rm {}/killed-{{replica}}", dir.display()),
    );
    let out = dir.join("report.md");
    let (_, stderr) = bench(&[
        "--replicas",
        &replicas,
        "--cluster",
        "1",
        "--group",
        "2",
        "--trials",
        "3",
        "--settle-ms",
        "100",
        "--kill",
        &kill,
        "--restart",
        &restart,
        "--out",
        out.to_str().unwrap(),
    ]);
    let report = std::fs::read_to_string(&out).unwrap_or_else(|_| panic!("{stderr}"));
    assert!(
        report.contains("Trials: 3, failed (no write in a later view within 10 s): 0."),
        "{report}"
    );
    assert!(
        report.contains("View changes the writer saw: 3."),
        "{report}"
    );
    assert!(
        report.contains("Kills by primary: {0: 1, 1: 1, 2: 1}."),
        "{report}"
    );
    for row in report
        .lines()
        .filter(|l| l.starts_with("| ") && l.ends_with(" |"))
    {
        let cells: Vec<&str> = row.split('|').map(str::trim).collect();
        if let Ok(failover) = cells[3].parse::<u64>() {
            assert!(failover >= DELAY.as_micros() as u64, "{row}");
        }
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A trial that cannot run, here a restart that fails the second time,
/// ends the run with a failure, and the report keeps the trials before it.
#[test]
fn a_run_stopped_by_a_failed_restart_still_reports_its_trials() {
    let dir = scratch("stopped");
    let replicas = group(&dir);
    let kill = format!("touch {}/killed-{{replica}}", dir.display());
    let restart = format!(
        "[ ! -e {d}/once ] && touch {d}/once && rm {d}/killed-{{replica}}",
        d = dir.display()
    );
    let out = dir.join("report.md");
    let (ok, stderr) = bench(&[
        "--replicas",
        &replicas,
        "--cluster",
        "1",
        "--group",
        "2",
        "--trials",
        "2",
        "--settle-ms",
        "100",
        "--kill",
        &kill,
        "--restart",
        &restart,
        "--out",
        out.to_str().unwrap(),
    ]);
    let report = std::fs::read_to_string(&out).unwrap_or_else(|_| panic!("{stderr}"));
    assert!(!ok, "{stderr}");
    assert!(report.contains("Trials: 1, failed"), "{report}");
    assert!(
        report.contains("Incomplete: trial 1 stopped the run: "),
        "{report}"
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

/// With no kill the writer only writes, and counts no view change.
#[test]
fn a_run_without_kills_counts_no_view_change() {
    let dir = scratch("quiet");
    let replicas = group(&dir);
    let out = dir.join("report.md");
    let (ok, stderr) = bench(&[
        "--replicas",
        &replicas,
        "--cluster",
        "1",
        "--group",
        "2",
        "--trials",
        "0",
        "--seconds",
        "1",
        "--out",
        out.to_str().unwrap(),
    ]);
    let report = std::fs::read_to_string(&out).unwrap();
    assert!(ok, "{stderr}");
    assert!(
        report.contains("No false view change: PASS (0 seen)."),
        "{report}"
    );
    assert!(!report.contains("Writes acknowledged: 0."), "{report}");
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Missing options are refused with the usage.
#[test]
fn incomplete_options_are_refused() {
    let (ok, stderr) = bench(&["--trials", "3"]);
    assert!(!ok && stderr.contains("expected --replicas"), "{stderr}");
}
