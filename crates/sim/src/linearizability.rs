//! The linearizability checker (document 06 section 1, "Checkers"): decides
//! whether one correct database, the reference model, could have produced a
//! client [`History`](crate::history::History). It catches a lost
//! acknowledged write and a stale read (document 02 section 11, invariants 2
//! and 7), a write executed twice (invariant 4) and a read of an uncommitted
//! write, as a call whose outcome no order of the calls explains.
//!
//! A history is linearizable when its calls can be put in one order that
//! respects real time (a call completed before another was invoked comes
//! first) and in which the model, applying each call in turn, gives each
//! completed call the outcome it got. An open call, one with no reply, may
//! have been executed or not: it may take any place after its invocation,
//! with any outcome, or none. An open read changes nothing, so it is left
//! out.
//!
//! The search is Wing and Gong's, with Lowe's cache: from each state it
//! tries every call that may come next, the calls invoked before the
//! earliest completion still unplaced, and backtracks, undoing the last
//! placement on the model, when none fits. A state is the set of calls
//! placed and the rows the model holds, both as a hash; a state seen
//! before is not explored again. Candidates are tried in the order of their
//! hints, the op number or commit timestamp the group says each call took
//! effect at (calls with none come last), so that a correct history with
//! right hints is placed without backtracking. A wrong hint only makes the
//! search slower: every placement is checked against the model and the
//! real-time order.
//!
//! An open write that stores nothing when it is tried stores nothing on
//! that branch ever after, as rows are never removed, so it is placed there
//! for good: every order that places it later does as well with it placed
//! now, and the search tries no other call in its stead.
//!
//! On failure, the history is cut to its shortest failing prefix (a call
//! completed after the cut becomes open). A prefix of a linearizable
//! history is linearizable, so the cut fails only where the original does,
//! and the call it cannot place is the first one that cannot be placed.
//! Runs of calls, halving down to one, are then dropped while the rest
//! still fails at that call: the result is a smaller failing history for a
//! reader, not a proof (the full search is that).
//!
//! Deterministic: ordered sets only, a fixed seed for the hashes of the
//! placed sets, and a budget counted in model applications, not in time.

use std::collections::BTreeSet;
use std::fmt;

use granite_base::checksum::checksum;
use granite_io::memory::SplitMix64;
use granite_schema::Catalog;

use crate::history::{Call, CallId};
use crate::model::harness::same_outcome;
use crate::model::{Engine, Model, Op, Outcome};

/// Model applications one search may make before it gives up undecided.
// shortcut: many open writes that store rows, or many clients, in a
// non-linearizable history can make the search exponential, and it then
// reports "undecided"; place an open write only where a later read needs
// it if a scenario hits it.
pub const BUDGET: u64 = 5_000_000;
/// Most searches minimisation runs after the prefix cut.
const SHRINK: u32 = 1_000;

/// What a search found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Linearizable,
    /// No order fits: at most `placed` calls could be placed, and then the
    /// completed call `blocked`, the first to have completed among those
    /// left, could not.
    Not {
        placed: usize,
        blocked: CallId,
    },
    /// The budget ran out first.
    Undecided,
}

/// A history that is not linearizable, or could not be decided.
#[derive(Clone, Debug)]
pub struct Violation {
    pub verdict: Verdict,
    /// Calls in the history.
    pub calls: usize,
    /// The first call that cannot be placed: where the shortest failing
    /// prefix fails.
    pub blocked: Option<(CallId, Call)>,
    /// The minimised history, each call with its id in the original.
    pub minimised: Vec<(CallId, Call)>,
}

/// Checks `calls`, a history in invocation order, against the model of
/// `catalog`.
pub fn check(catalog: &Catalog, calls: &[Call]) -> Result<(), Box<Violation>> {
    let numbered: Vec<(CallId, Call)> = (0..).zip(calls.iter().cloned()).collect();
    let verdict = search(catalog, &numbered);
    let (blocked, minimised) = match verdict {
        Verdict::Linearizable => return Ok(()),
        Verdict::Not { .. } => {
            let (blocked, minimised) = minimise(catalog, numbered);
            (Some((blocked, calls[blocked as usize].clone())), minimised)
        }
        Verdict::Undecided => (None, Vec::new()),
    };
    Err(Box::new(Violation {
        verdict,
        calls: calls.len(),
        blocked,
        minimised,
    }))
}

/// The search alone, over calls numbered by their id.
pub fn search(catalog: &Catalog, calls: &[(CallId, Call)]) -> Verdict {
    Search::new(catalog, calls).run()
}

/// The call the shortest failing prefix of a failing history cannot
/// place, and the prefix with runs of calls dropped while it still fails
/// there (see the module documentation).
fn minimise(catalog: &Catalog, calls: Vec<(CallId, Call)>) -> (CallId, Vec<(CallId, Call)>) {
    let prefix = |cut: u64| -> Vec<(CallId, Call)> {
        let mut kept = Vec::new();
        for (id, call) in calls.iter().filter(|(_, c)| c.invoked <= cut) {
            let mut call = call.clone();
            call.reply = call.reply.filter(|r| r.completed <= cut);
            kept.push((*id, call));
        }
        kept
    };
    let mut positions: Vec<u64> = (calls.iter())
        .flat_map(|(_, c)| [Some(c.invoked), c.reply.as_ref().map(|r| r.completed)])
        .flatten()
        .collect();
    positions.sort_unstable();
    // The whole history fails, and so does every prefix longer than one that fails.
    let (mut lo, mut hi) = (0, positions.len() - 1);
    while lo < hi {
        let mid = (lo + hi) / 2;
        match search(catalog, &prefix(positions[mid])) {
            Verdict::Not { .. } => hi = mid,
            _ => lo = mid + 1,
        }
    }
    let mut history = prefix(positions[hi]);
    let Verdict::Not { blocked, .. } = search(catalog, &history) else {
        unreachable!("the prefix fails");
    };
    let fails = |h: &[(CallId, Call)]| matches!(search(catalog, h), Verdict::Not { blocked: b, .. } if b == blocked);
    let mut searches = 0;
    let mut chunk = history.len().div_ceil(2);
    loop {
        let mut end = history.len();
        while end > 0 && searches < SHRINK {
            let start = end.saturating_sub(chunk);
            let mut smaller = history.clone();
            smaller.drain(start..end);
            searches += 1;
            if fails(&smaller) {
                history = smaller;
            }
            end = start;
        }
        if chunk <= 1 || searches == SHRINK {
            return (blocked, history);
        }
        chunk = chunk.div_ceil(2);
    }
}

struct Search<'a> {
    calls: Vec<&'a (CallId, Call)>,
    /// Each call's term in the hash of a set of calls.
    term: Vec<u128>,
    model: Model,
    /// The hash of the model's rows.
    rows: u128,
    /// The hash of the calls placed.
    placed: u128,
    /// Calls not placed, in hint order.
    pending: BTreeSet<u32>,
    /// Completed calls not placed, by completion.
    unreturned: BTreeSet<(u64, u32)>,
    /// The calls placed, in order.
    order: Vec<Placed>,
    seen: BTreeSet<(u128, u128)>,
    /// The timestamp of the last application: only increasing, as the
    /// model requires, though the model goes back.
    ts: u64,
    applied: u64,
}

impl<'a> Search<'a> {
    fn new(catalog: &Catalog, calls: &'a [(CallId, Call)]) -> Self {
        // An open read changes nothing, whether it ran or not.
        let mut live: Vec<&(CallId, Call)> = (calls.iter())
            .filter(|(_, c)| c.reply.is_some() || matches!(c.op, Op::Insert { .. }))
            .collect();
        // A call's index is its place in hint order: calls by hint, then
        // those with none, by invocation.
        live.sort_by_key(|(id, c)| (c.hint.is_none(), c.hint, c.invoked, *id));
        let mut random = SplitMix64(0x4c49_4e45_4152);
        let term = (live.iter())
            .map(|_| u128::from(random.next_u64()) << 64 | u128::from(random.next_u64()))
            .collect();
        let model = Model::new(catalog);
        let unreturned = (0..)
            .zip(&live)
            .filter_map(|(i, (_, c))| Some((c.reply.as_ref()?.completed, i)))
            .collect();
        Search {
            pending: (0..).zip(&live).map(|(i, _)| i).collect(),
            calls: live,
            term,
            model,
            rows: 0,
            placed: 0,
            unreturned,
            order: Vec::new(),
            seen: BTreeSet::new(),
            ts: 0,
            applied: 0,
        }
    }

    fn run(&mut self) -> Verdict {
        // Where in hint order to look for the next candidate; `None` once
        // there is none left to try in this state.
        let mut from = Some(0);
        let mut deepest: Option<(usize, u32)> = None;
        loop {
            let Some(&(deadline, first)) = self.unreturned.first() else {
                return Verdict::Linearizable;
            };
            let mut advanced = false;
            while let Some(c) = from.and_then(|from| self.candidate(from, deadline)) {
                from = c.checked_add(1);
                if self.applied >= BUDGET {
                    return Verdict::Undecided;
                }
                if self.place(c, from) {
                    from = Some(0);
                    advanced = true;
                    break;
                }
            }
            if advanced {
                continue;
            }
            if deepest.is_none_or(|(d, _)| self.order.len() > d) {
                deepest = Some((self.order.len(), first));
            }
            let Some(last) = self.order.pop() else {
                let (placed, blocked) = deepest.expect("set above");
                let blocked = self.calls[blocked as usize].0;
                return Verdict::Not { placed, blocked };
            };
            let (c, call) = (last.call, &self.calls[last.call as usize].1);
            self.placed ^= self.term[c as usize];
            self.rows ^= last.rows;
            if last.changed {
                self.model.undo(last.ts, &call.op);
            }
            self.pending.insert(c);
            if let Some(r) = &call.reply {
                self.unreturned.insert((r.completed, c));
            }
            from = last.resume;
        }
    }

    /// The first call at or after `from` in hint order that may be placed
    /// next: one invoked before `deadline`, the earliest completion of a
    /// call not yet placed.
    fn candidate(&self, from: u32, deadline: u64) -> Option<u32> {
        (self.pending.range(from..).copied()).find(|&c| self.calls[c as usize].1.invoked < deadline)
    }

    /// Places call `c` next if the model gives it its outcome and the state
    /// it leads to is new, the place to look for another candidate in its
    /// stead being `resume`; otherwise leaves the state as it was.
    fn place(&mut self, c: u32, resume: Option<u32>) -> bool {
        let call = &self.calls[c as usize].1;
        self.ts += 1;
        self.applied += 1;
        let got = self.model.apply(self.ts, &call.op);
        let (rows, changed) = delta(&call.op, &got);
        let fits = (call.reply.as_ref()).is_none_or(|r| same_outcome(&r.outcome, &got));
        // Placed for good (see the module documentation).
        let resume = if call.reply.is_none() && !changed {
            None
        } else {
            resume
        };
        let placed = self.placed ^ self.term[c as usize];
        if fits && self.seen.insert((placed, self.rows ^ rows)) {
            self.rows ^= rows;
            self.placed = placed;
            self.order.push(Placed {
                call: c,
                ts: self.ts,
                rows,
                changed,
                resume,
            });
            self.pending.remove(&c);
            if let Some(r) = &call.reply {
                self.unreturned.remove(&(r.completed, c));
            }
            return true;
        }
        if changed {
            self.model.undo(self.ts, &call.op);
        }
        false
    }
}

/// A call placed, and what undoes it.
struct Placed {
    call: u32,
    /// The timestamp it was applied at.
    ts: u64,
    /// Its change to the hash of the model's rows.
    rows: u128,
    /// Whether it stored rows.
    changed: bool,
    /// Where to look for a candidate to try in its place.
    resume: Option<u32>,
}

/// The change an applied op made to the hash of the model's rows, and
/// whether it changed the rows at all: the rows an insert stored.
fn delta(op: &Op, outcome: &Outcome) -> (u128, bool) {
    let (Op::Insert { table, rows }, Outcome::Inserted(failed)) = (op, outcome) else {
        return (0, false);
    };
    let mut hash = 0;
    let mut changed = false;
    for (i, row) in (0u32..).zip(rows) {
        if failed.iter().all(|f| f.0 != i) {
            // The debug form tells apart exactly the values `same` does:
            // every NaN prints as NaN, and -0.0 as -0.0.
            hash ^= checksum(format!("{table} {row:?}").as_bytes());
            changed = true;
        }
    }
    (hash, changed)
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (placed, blocked) = match (self.verdict, &self.blocked) {
            (Verdict::Not { placed, .. }, Some(blocked)) => (placed, blocked),
            _ => {
                return write!(
                    f,
                    "undecided: {} calls not checked within {BUDGET} model applications",
                    self.calls
                );
            }
        };
        writeln!(
            f,
            "not linearizable: at most {placed} of {} calls fit one order; the first call that \
             cannot be placed is",
            self.calls
        )?;
        writeln!(f, "  {}", line(blocked))?;
        writeln!(f, "minimised history, {} calls:", self.minimised.len())?;
        for call in &self.minimised {
            writeln!(f, "  {}", line(call))?;
        }
        Ok(())
    }
}

fn line((id, call): &(CallId, Call)) -> String {
    let head = format!(
        "#{id} client {} invoked at {} ns (position {})",
        call.client, call.at, call.invoked
    );
    match &call.reply {
        Some(r) => format!(
            "{head}, replied at {} ns (position {}, hint {:?}): {:?} => {:?}",
            r.at, r.completed, call.hint, call.op, r.outcome
        ),
        None => format!("{head}, no reply (hint {:?}): {:?}", call.hint, call.op),
    }
}

#[cfg(test)]
mod tests;
