//! `granite bench failover`: failover time on real machines (T2.2.14,
//! document 02 section 0 and invariant 8). The runbook is
//! `bench/results/t2-2-14-failover-harness.md`.
//!
//! A writer sends one-event inserts to one group, one at a time, and follows
//! the primary by the view of each reply and of the view hint. A request
//! with no answer within [`TIMEOUT`], the client retry timeout of the
//! budget, goes to the next replica. Each trial waits until writes have
//! been acknowledged for `--settle-ms`, runs the `--kill` command on the
//! primary, and measures the time from the start of that command to the
//! first write acknowledged in a later view; then it runs `--restart`. The
//! time includes the kill command itself, so it is an upper bound, and the
//! report gives each command's duration. With `--trials 0` the writer only
//! writes for `--seconds`, and the report counts the view changes it saw:
//! the 24-hour run.
//!
//! Kill and restart are the operator's commands, run with `sh -c`, with
//! `{replica}` replaced by the primary's index and `{address}` by its
//! address.
#![expect(
    clippy::disallowed_types,
    clippy::disallowed_methods,
    reason = "a tool for real machines: it reads the clock, opens sockets, runs commands and \
              writes its report; no replicated code runs here"
)]

use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::mem::offset_of;
use std::net::{TcpStream, ToSocketAddrs};
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime};

use granite_base::checksum::checksum;
use granite_base::constants::FORMAT;
use granite_base::header::{Command, Header, Operation, VERSION};

const HEADER: usize = FORMAT.header_size as usize;
/// How long a request waits for its answer: the client retry timeout of
/// document 02 section 0.
const TIMEOUT: Duration = Duration::from_millis(50);
/// How long a trial waits for writes to settle, and then for a write in a
/// later view, before it counts as failed.
const PATIENCE: Duration = Duration::from_secs(10);
/// Invariant 8's bound, and the longest failover the gate allows.
const BOUND: u64 = 200_000;
const WORST: u64 = 500_000;

const USAGE: &str = "granite bench failover: expected --replicas <address,...> --cluster <id> \
     --group <id> --out <path>, and either --trials <n> --kill <command> --restart <command> \
     [--settle-ms <ms>], or --trials 0 --seconds <s>";

struct Options {
    replicas: Vec<String>,
    cluster: u128,
    group: u32,
    trials: u32,
    seconds: u64,
    settle: Duration,
    kill: String,
    restart: String,
    out: String,
}

fn options(args: &[String]) -> Option<Options> {
    let mut o = Options {
        replicas: Vec::new(),
        cluster: 0,
        group: 0,
        trials: 1_000,
        seconds: 0,
        settle: Duration::from_secs(1),
        kill: String::new(),
        restart: String::new(),
        out: String::new(),
    };
    for pair in args.chunks(2) {
        let [name, value] = pair else { return None };
        match name.as_str() {
            "--replicas" => o.replicas = value.split(',').map(String::from).collect(),
            "--cluster" => o.cluster = value.parse().ok()?,
            "--group" => o.group = value.parse().ok()?,
            "--trials" => o.trials = value.parse().ok()?,
            "--seconds" => o.seconds = value.parse().ok()?,
            "--settle-ms" => o.settle = Duration::from_millis(value.parse().ok()?),
            "--kill" => o.kill.clone_from(value),
            "--restart" => o.restart.clone_from(value),
            "--out" => o.out.clone_from(value),
            _ => return None,
        }
    }
    let kills = o.trials > 0 && !o.kill.is_empty() && !o.restart.is_empty();
    let quiet = o.trials == 0 && o.seconds > 0;
    let group = !o.replicas.is_empty() && o.cluster != 0 && !o.out.is_empty();
    (group && (kills || quiet)).then_some(o)
}

/// Request number `number` of client `client`, sealed: an insert of one
/// event, a one-byte body.
fn request(cluster: u128, group: u32, client: u128, number: u32) -> Vec<u8> {
    let body = [1];
    let mut bytes = vec![0; HEADER + body.len()];
    let mut put = |offset: usize, value: &[u8]| {
        bytes[offset..offset + value.len()].copy_from_slice(value);
    };
    put(offset_of!(Header, cluster), &cluster.to_le_bytes());
    put(offset_of!(Header, client), &client.to_le_bytes());
    put(offset_of!(Header, group), &group.to_le_bytes());
    put(offset_of!(Header, request), &number.to_le_bytes());
    put(offset_of!(Header, command), &[Command::Request as u8]);
    put(offset_of!(Header, operation), &[Operation::Insert as u8]);
    put(offset_of!(Header, version), &[VERSION]);
    put(HEADER, &body);
    let size = u32::try_from(bytes.len()).expect("small");
    bytes[offset_of!(Header, size)..][..4].copy_from_slice(&size.to_le_bytes());
    let body = checksum(&bytes[HEADER..]);
    bytes[offset_of!(Header, checksum_body)..][..16].copy_from_slice(&body.to_le_bytes());
    // The header checksum covers the header from checksum_body on.
    let sum = checksum(&bytes[offset_of!(Header, checksum_body)..HEADER]);
    bytes[..16].copy_from_slice(&sum.to_le_bytes());
    debug_assert!(Header::decode(&bytes).is_ok());
    bytes
}

/// The header of the next message on `stream`, whose body is checked and
/// dropped: replies and hints carry nothing else the writer reads.
fn receive(stream: &mut TcpStream) -> io::Result<Header> {
    let invalid = |e| io::Error::new(io::ErrorKind::InvalidData, format!("{e:?}"));
    let mut bytes = vec![0; HEADER];
    stream.read_exact(&mut bytes)?;
    let size = Header::decode(&bytes).map_err(invalid)?.size.get() as usize;
    bytes.resize(size, 0);
    stream.read_exact(&mut bytes[HEADER..])?;
    let header = *Header::decode(&bytes).map_err(invalid)?;
    header.check_body(&bytes[HEADER..]).map_err(invalid)?;
    Ok(header)
}

/// A client of one group that writes one event at a time.
struct Writer {
    replicas: Vec<String>,
    cluster: u128,
    group: u32,
    client: u128,
    request: u32,
    /// The replica it sends to: the primary, as far as it knows.
    target: usize,
    connection: Option<TcpStream>,
    /// The highest view seen in a reply or hint, and the views it rose by.
    view: Option<u32>,
    view_changes: u64,
    writes: u64,
}

impl Writer {
    /// Writes one event: the view of the reply, once acknowledged. `None`
    /// if a hint moved the writer to another replica, or no answer came
    /// within [`TIMEOUT`], which moves it to the next one.
    fn write(&mut self) -> Option<u32> {
        match self.try_write() {
            Ok(view) => view,
            Err(_) => {
                self.connection = None;
                self.target = (self.target + 1) % self.replicas.len();
                None
            }
        }
    }

    fn try_write(&mut self) -> io::Result<Option<u32>> {
        if self.connection.is_none() {
            let address = (self.replicas[self.target].to_socket_addrs()?.next())
                .ok_or_else(|| io::Error::other("no address"))?;
            let stream = TcpStream::connect_timeout(&address, TIMEOUT)?;
            stream.set_read_timeout(Some(TIMEOUT))?;
            stream.set_nodelay(true)?;
            self.connection = Some(stream);
        }
        self.request += 1;
        let request = request(self.cluster, self.group, self.client, self.request);
        let stream = self.connection.as_mut().expect("connected");
        stream.write_all(&request)?;
        loop {
            let header = receive(self.connection.as_mut().expect("connected"))?;
            let view = header.view.get();
            self.saw(view);
            match header.command() {
                // The view hint; only its view is read.
                Some(Command::Pong) => {
                    let primary = view as usize % self.replicas.len();
                    if primary != self.target {
                        self.target = primary;
                        self.connection = None;
                        return Ok(None);
                    }
                }
                Some(Command::Reply) if header.request.get() == self.request => {
                    self.writes += 1;
                    return Ok(Some(view));
                }
                _ => {} // A late reply to an earlier request.
            }
        }
    }

    fn saw(&mut self, view: u32) {
        if let Some(seen) = self.view
            && view > seen
        {
            self.view_changes += u64::from(view - seen);
        }
        self.view = Some(self.view.map_or(view, |seen| seen.max(view)));
    }

    /// Writes until writes have been acknowledged for `settle` in a row:
    /// the view of the last one, or `None` after [`PATIENCE`].
    fn settle(&mut self, settle: Duration) -> Option<u32> {
        let start = Instant::now();
        let mut since = None;
        while start.elapsed() < PATIENCE {
            match self.write() {
                Some(view) if since.get_or_insert_with(Instant::now).elapsed() >= settle => {
                    return Some(view);
                }
                Some(_) => {}
                None => since = None,
            }
        }
        None
    }
}

/// One kill of a primary.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Trial {
    primary: usize,
    /// Microseconds the kill command ran.
    kill: u64,
    /// Microseconds from the start of the kill command to the first write
    /// acknowledged in a later view; `None` if none came within [`PATIENCE`].
    failover: Option<u64>,
}

/// Runs `command` with `{replica}` and `{address}` filled in.
fn shell(command: &str, replica: usize, address: &str) -> Result<(), String> {
    let command =
        (command.replace("{replica}", &replica.to_string())).replace("{address}", address);
    let status = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .status()
        .map_err(|e| format!("{command}: {e}"))?;
    status
        .success()
        .then_some(())
        .ok_or_else(|| format!("{command}: {status}"))
}

fn micros(d: Duration) -> u64 {
    u64::try_from(d.as_micros()).unwrap_or(u64::MAX)
}

fn trial(writer: &mut Writer, o: &Options) -> Result<Trial, String> {
    let view = writer
        .settle(o.settle)
        .ok_or("writes are not acknowledged; is the group up?")?;
    let primary = view as usize % o.replicas.len();
    let start = Instant::now();
    shell(&o.kill, primary, &o.replicas[primary])?;
    let kill = micros(start.elapsed());
    let mut failover = None;
    while failover.is_none() && start.elapsed() < PATIENCE {
        if writer.write().is_some_and(|v| v > view) {
            failover = Some(micros(start.elapsed()));
        }
    }
    shell(&o.restart, primary, &o.replicas[primary])?;
    Ok(Trial {
        primary,
        kill,
        failover,
    })
}

/// The nearest-rank percentile `per_mille` of `sorted`, which is not empty.
fn percentile(sorted: &[u64], per_mille: usize) -> u64 {
    assert!(!sorted.is_empty() && per_mille <= 1_000);
    sorted[(sorted.len() * per_mille).div_ceil(1_000).max(1) - 1]
}

/// Whether the trials meet the gate: under 200 ms in at least 99.9% of
/// them and none over 500 ms, a failed trial counting as over.
fn passes(trials: &[Trial]) -> bool {
    let under = trials
        .iter()
        .filter(|t| t.failover.is_some_and(|f| f < BOUND))
        .count();
    let worst = trials
        .iter()
        .all(|t| t.failover.is_some_and(|f| f <= WORST));
    !trials.is_empty() && under * 1_000 >= trials.len() * 999 && worst
}

/// The report of a run: what was run, the raw numbers, the distribution and
/// the verdicts.
fn report(command: &str, trials: &[Trial], writes: u64, view_changes: u64, seconds: u64) -> String {
    let mut out = format!(
        "# Failover measurement\n\nCommand: `{command}`\n\nOne group per node. Fill in the \
         hardware, the commit and the kill method (document 06 section 0).\n\n"
    );
    out +=
        &format!("Writes acknowledged: {writes}. View changes the writer saw: {view_changes}.\n\n");
    if trials.is_empty() && seconds > 0 {
        let verdict = if view_changes == 0 { "PASS" } else { "FAIL" };
        out += &format!(
            "No kills, {seconds} s of writes. No false view change: {verdict} ({view_changes} \
             seen).\n"
        );
        return out;
    }
    let mut times: Vec<u64> = trials.iter().filter_map(|t| t.failover).collect();
    times.sort_unstable();
    let failed = trials.len() - times.len();
    let mut by_primary = BTreeMap::new();
    for t in trials {
        *by_primary.entry(t.primary).or_insert(0) += 1;
    }
    out += &format!(
        "Trials: {}, failed (no write in a later view within {} s): {failed}. Kills by primary: \
         {by_primary:?}.\n\n",
        trials.len(),
        PATIENCE.as_secs()
    );
    if let Some(&max) = times.last() {
        let under = times.iter().filter(|&&t| t < BOUND).count();
        let over = times.iter().filter(|&&t| t > WORST).count() + failed;
        out += &format!(
            "| p50 | p99 | p99.9 | max | under 200 ms | over 500 ms or failed |\n|---|---|---|---|---|---|\n\
             | {} µs | {} µs | {} µs | {max} µs | {under} of {} | {over} |\n\n",
            percentile(&times, 500),
            percentile(&times, 990),
            percentile(&times, 999),
            trials.len(),
        );
    }
    let verdict = if passes(trials) { "PASS" } else { "FAIL" };
    out += &format!(
        "Under 200 ms in at least 99.9% of trials and never over 500 ms: {verdict}.\n\n\
         ## Trials\n\nMicroseconds from the start of the kill command to the first write \
         acknowledged in a later view, and the kill command's own duration.\n\n\
         | Trial | Primary | Failover µs | Kill µs |\n|---|---|---|---|\n"
    );
    for (i, t) in trials.iter().enumerate() {
        let failover = t.failover.map_or(String::from("none"), |f| f.to_string());
        out += &format!("| {i} | {} | {failover} | {} |\n", t.primary, t.kill);
    }
    out
}

/// `granite bench failover <options>`.
pub fn main(args: &[String]) -> ExitCode {
    let Some(o) = options(args) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let mut writer = Writer {
        replicas: o.replicas.clone(),
        cluster: o.cluster,
        group: o.group,
        client: u128::from(std::process::id()) << 64 | now.as_nanos() & u128::from(u64::MAX),
        request: 0,
        target: 0,
        connection: None,
        view: None,
        view_changes: 0,
        writes: 0,
    };
    let mut trials = Vec::new();
    // A trial that cannot run ends the run, but the trials before it are
    // still reported.
    let mut error = None;
    for i in 0..o.trials {
        match trial(&mut writer, &o) {
            Ok(t) => {
                eprintln!("trial {i}: {t:?}");
                trials.push(t);
            }
            Err(e) => {
                error = Some(format!("trial {i} stopped the run: {e}"));
                break;
            }
        }
    }
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(o.seconds) {
        writer.write();
    }
    let command = format!("granite bench failover {}", args.join(" "));
    let mut text = report(
        &command,
        &trials,
        writer.writes,
        writer.view_changes,
        o.seconds,
    );
    if let Some(error) = &error {
        eprintln!("granite bench failover: {error}");
        text = format!("{text}\nIncomplete: {error}. FAIL.\n");
    }
    if let Err(error) = std::fs::write(&o.out, &text) {
        eprintln!("granite bench failover: {}: {error}", o.out);
        return ExitCode::FAILURE;
    }
    print!("{text}");
    let quiet = o.trials == 0 && writer.view_changes == 0;
    let pass = error.is_none() && (quiet || passes(&trials));
    if pass {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_decodes_with_its_fields() {
        let bytes = request(7, 3, 9, 42);
        let header = Header::decode(&bytes).unwrap();
        assert_eq!(header.check_body(&bytes[HEADER..]), Ok(()));
        assert_eq!(header.command(), Some(Command::Request));
        assert_eq!(header.operation(), Some(Operation::Insert));
        let fields = (
            header.cluster.get(),
            header.group.get(),
            header.client.get(),
        );
        assert_eq!((fields, header.request.get()), ((7, 3, 9), 42));
    }

    #[test]
    fn percentiles_are_nearest_rank() {
        let v: Vec<u64> = (1..=1_000).collect();
        assert_eq!(
            [500, 990, 999, 1_000].map(|p| percentile(&v, p)),
            [500, 990, 999, 1_000]
        );
        assert_eq!(percentile(&[5], 999), 5);
        assert_eq!(percentile(&[1, 2, 3], 0), 1);
    }

    fn trials(failovers: &[Option<u64>]) -> Vec<Trial> {
        (failovers.iter().enumerate())
            .map(|(i, &failover)| Trial {
                primary: i % 3,
                kill: 1_000,
                failover,
            })
            .collect()
    }

    /// The gate: at least 99.9% under 200 ms, none over 500 ms, none failed.
    #[test]
    fn the_verdict_follows_the_gate() {
        let fast = vec![Some(120_000); 1_000];
        assert!(passes(&trials(&fast)));
        let mut one_slow = fast.clone();
        one_slow[0] = Some(400_000);
        assert!(passes(&trials(&one_slow)), "one in 1,000 may be slower");
        let mut two_slow = one_slow.clone();
        two_slow[1] = Some(200_000);
        assert!(!passes(&trials(&two_slow)), "200 ms is not under 200 ms");
        let mut too_slow = fast.clone();
        too_slow[0] = Some(500_001);
        assert!(!passes(&trials(&too_slow)));
        let mut failed = fast;
        failed[0] = None;
        assert!(!passes(&trials(&failed)));
        assert!(!passes(&[]));
    }

    #[test]
    fn the_report_gives_the_distribution_the_raw_numbers_and_the_verdict() {
        let run = trials(&[Some(90_000), Some(110_000), None]);
        let text = report("granite bench failover --trials 3", &run, 1_234, 2, 0);
        assert!(
            text.contains("Command: `granite bench failover --trials 3`"),
            "{text}"
        );
        assert!(text.contains("Writes acknowledged: 1234. View changes the writer saw: 2."));
        assert!(text.contains("Trials: 3, failed (no write in a later view within 10 s): 1."));
        assert!(text.contains("| 90000 µs | 110000 µs | 110000 µs | 110000 µs | 2 of 3 | 1 |"));
        assert!(text.contains("never over 500 ms: FAIL."));
        assert!(text.contains("| 2 | 2 | none | 1000 |"));
        let quiet = report("granite bench failover --trials 0", &[], 10, 0, 86_400);
        assert!(
            quiet.contains("No kills, 86400 s of writes. No false view change: PASS (0 seen).")
        );
        assert!(report("x", &[], 10, 1, 1).contains("No false view change: FAIL (1 seen)."));
    }
}
