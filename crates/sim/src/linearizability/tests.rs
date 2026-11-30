//! Hand-written histories, linearizable and not, one per defect the
//! checker must catch; calls with no reply, executed and not; wrong hints;
//! the minimised report; and the 100,000-call timing.

use super::*;
use crate::clients::catalog;
use crate::history::History;
use crate::model::Duplicate;
use crate::model::workload::Workload;
use granite_types::Value;

fn row(k: u8, a: u8, v: u8) -> Vec<Value> {
    vec![Value::U8(k), Value::U8(a), Value::U8(0), Value::U8(v)]
}

fn insert(rows: &[Vec<Value>]) -> Op {
    Op::Insert {
        table: 0,
        rows: rows.to_vec(),
    }
}

/// A get of `(k, a, 0)`, returning `v`.
fn get(k: u8, a: u8) -> Op {
    Op::Get {
        table: 0,
        keys: vec![vec![Value::U8(k), Value::U8(a), Value::U8(0)]],
        columns: vec![3],
    }
}

fn got(v: Option<u8>) -> Outcome {
    Outcome::Got(vec![v.map(|v| vec![Value::U8(v)])])
}

fn ok() -> Outcome {
    Outcome::Inserted(Vec::new())
}

/// A history written as steps: `Invoke(client, op)` opens a call on the
/// client, `Reply(client, outcome, hint)` completes the client's open call.
enum Step {
    Invoke(u32, Op),
    Reply(u32, Outcome, u64),
}
use Step::{Invoke, Reply};

fn history(steps: Vec<Step>) -> Vec<Call> {
    let mut h = History::default();
    let mut open: Vec<(u32, CallId)> = Vec::new();
    for (at, step) in (0..).zip(steps) {
        match step {
            Invoke(client, op) => open.push((client, h.invoke(client, at, op))),
            Reply(client, outcome, hint) => {
                let i = open.iter().position(|o| o.0 == client).expect("open");
                h.complete(open.remove(i).1, at, outcome, hint);
            }
        }
    }
    h.calls().to_vec()
}

fn verdict(calls: &[Call]) -> Verdict {
    let numbered: Vec<(CallId, Call)> = (0..).zip(calls.iter().cloned()).collect();
    search(&catalog(), &numbered)
}

fn linearizable(steps: Vec<Step>) -> bool {
    verdict(&history(steps)) == Verdict::Linearizable
}

#[test]
fn an_empty_history_is_linearizable() {
    assert!(linearizable(Vec::new()));
}

#[test]
fn sequential_calls_must_match_the_model_in_order() {
    let write_then_read = |seen: Option<u8>| {
        linearizable(vec![
            Invoke(1, insert(&[row(0, 0, 5)])),
            Reply(1, ok(), 1),
            Invoke(2, get(0, 0)),
            Reply(2, got(seen), 2),
        ])
    };
    assert!(write_then_read(Some(5)));
    assert!(!write_then_read(None));
    assert!(!write_then_read(Some(6)));
}

#[test]
fn concurrent_calls_may_take_effect_in_either_order() {
    for seen in [None, Some(5)] {
        assert!(linearizable(vec![
            Invoke(1, insert(&[row(0, 0, 5)])),
            Invoke(2, get(0, 0)),
            Reply(2, got(seen), 2),
            Reply(1, ok(), 1),
        ]));
    }
}

#[test]
fn a_rejected_call_must_be_rejected_by_the_model_too() {
    let unknown_table = Op::Get {
        table: 9,
        keys: Vec::new(),
        columns: Vec::new(),
    };
    let rejected = Outcome::Rejected(crate::model::Reject::UnknownTable);
    assert!(linearizable(vec![
        Invoke(1, unknown_table.clone()),
        Reply(1, rejected.clone(), 1)
    ]));
    assert!(!linearizable(vec![
        Invoke(1, get(0, 0)),
        Reply(1, rejected, 1)
    ]));
}

/// Invariant 2: an acknowledged write that a later view no longer holds.
/// Later reads miss it, and an insert of the same key with other content
/// succeeds instead of finding it.
#[test]
fn a_lost_acknowledged_write_is_not_linearizable() {
    let steps = |lost: bool| {
        vec![
            Invoke(1, insert(&[row(0, 0, 5)])),
            Reply(1, ok(), 1),
            Invoke(2, insert(&[row(0, 0, 6)])),
            match lost {
                true => Reply(2, ok(), 2),
                false => Reply(
                    2,
                    Outcome::Inserted(vec![(0, Duplicate::ExistsDifferent)]),
                    2,
                ),
            },
            Invoke(3, get(0, 0)),
            Reply(3, got(Some(if lost { 6 } else { 5 })), 3),
        ]
    };
    assert!(linearizable(steps(false)));
    assert!(!linearizable(steps(true)));
}

/// Invariant 7: a deposed primary serves a read without the write the new
/// primary acknowledged before the read was sent.
#[test]
fn a_stale_read_is_not_linearizable() {
    let steps = |second: Option<u8>| {
        vec![
            Invoke(1, get(0, 0)),
            Reply(1, got(None), 1),
            Invoke(2, insert(&[row(0, 0, 5)])),
            Reply(2, ok(), 2),
            Invoke(1, get(0, 0)),
            Reply(1, got(second), 1),
        ]
    };
    assert!(linearizable(steps(Some(5))));
    assert!(!linearizable(steps(None)));
}

/// Invariant 4: a retried insert executed again finds its own rows and
/// replies that they exist.
#[test]
fn a_write_executed_twice_is_not_linearizable() {
    let identical = Outcome::Inserted(vec![(0, Duplicate::ExistsIdentical)]);
    // Executed once, the retry's reply is the first execution's.
    assert!(linearizable(vec![
        Invoke(1, insert(&[row(0, 0, 5)])),
        Reply(1, ok(), 1),
    ]));
    assert!(!linearizable(vec![
        Invoke(1, insert(&[row(0, 0, 5)])),
        Reply(1, identical.clone(), 2),
    ]));
    // The same reply is right if another client wrote the row first.
    assert!(linearizable(vec![
        Invoke(2, insert(&[row(0, 0, 5)])),
        Invoke(1, insert(&[row(0, 0, 5)])),
        Reply(1, identical, 2),
    ]));
}

/// A read sees a write that was prepared and never committed: the write's
/// client got no reply, and a later read no longer sees it.
#[test]
fn a_read_of_an_uncommitted_write_is_not_linearizable() {
    let steps = |later: Option<u8>| {
        vec![
            Invoke(1, insert(&[row(0, 0, 5)])),
            Invoke(2, get(0, 0)),
            Reply(2, got(Some(5)), 1),
            Invoke(2, get(0, 0)),
            Reply(2, got(later), 1),
        ]
    };
    assert!(linearizable(steps(Some(5))));
    assert!(!linearizable(steps(None)));
}

/// A call with no reply may have been executed or not, and either is
/// linearizable; it may not have been executed twice, or both before and
/// after a read.
#[test]
fn a_call_with_no_reply_is_possibly_executed() {
    for seen in [None, Some(5)] {
        assert!(linearizable(vec![
            Invoke(1, insert(&[row(0, 0, 5)])),
            Invoke(2, get(0, 0)),
            Reply(2, got(seen), 1),
        ]));
    }
    // Executed: the row is seen, and a later insert of the same key finds it.
    assert!(linearizable(vec![
        Invoke(1, insert(&[row(0, 0, 5)])),
        Invoke(2, insert(&[row(0, 0, 6)])),
        Reply(
            2,
            Outcome::Inserted(vec![(0, Duplicate::ExistsDifferent)]),
            2
        ),
    ]));
    // Not executed: the later insert stores its own row.
    assert!(linearizable(vec![
        Invoke(1, insert(&[row(0, 0, 5)])),
        Invoke(2, insert(&[row(0, 0, 6)])),
        Reply(2, ok(), 2),
        Invoke(2, get(0, 0)),
        Reply(2, got(Some(6)), 3),
    ]));
    // An open call's effect is atomic: both its rows or neither.
    let pair = |a: Option<u8>, b: Option<u8>| {
        linearizable(vec![
            Invoke(1, insert(&[row(0, 0, 5), row(0, 1, 5)])),
            Invoke(
                2,
                Op::Get {
                    table: 0,
                    keys: vec![
                        vec![Value::U8(0), Value::U8(0), Value::U8(0)],
                        vec![Value::U8(0), Value::U8(1), Value::U8(0)],
                    ],
                    columns: vec![3],
                },
            ),
            Reply(
                2,
                Outcome::Got(vec![
                    a.map(|v| vec![Value::U8(v)]),
                    b.map(|v| vec![Value::U8(v)]),
                ]),
                1,
            ),
        ])
    };
    assert!(pair(None, None) && pair(Some(5), Some(5)));
    assert!(!pair(Some(5), None) && !pair(None, Some(5)));
    // An open read constrains nothing.
    assert!(linearizable(vec![Invoke(1, get(0, 0))]));
}

/// Hints only order the search. Hints that put a read before a write that
/// completed before the read was invoked cannot make the read's stale
/// result fit; reversed or equal hints change no verdict.
#[test]
fn a_wrong_hint_cannot_change_the_verdict() {
    let stale = |hints: [u64; 2]| {
        verdict(&history(vec![
            Invoke(1, insert(&[row(0, 0, 5)])),
            Reply(1, ok(), hints[0]),
            Invoke(2, get(0, 0)),
            Reply(2, got(None), hints[1]),
        ]))
    };
    for hints in [[1, 2], [2, 1], [7, 7], [u64::MAX, 0]] {
        assert!(
            matches!(stale(hints), Verdict::Not { blocked: 1, .. }),
            "{hints:?}"
        );
    }
    // Every permutation of wrong hints, on generated histories with and
    // without a defect, gives the verdict of the right ones.
    for seed in 0..20 {
        let right = generate(seed, 60, 6, false);
        let broken = lose_a_write(&right);
        let mut wrong = SplitMix64(seed);
        for calls in [right, broken] {
            let want = verdict(&calls);
            assert_ne!(want, Verdict::Undecided);
            for _ in 0..5 {
                let mut shuffled = calls.clone();
                for c in &mut shuffled {
                    c.hint = (!wrong.next_u64().is_multiple_of(4)).then(|| wrong.next_u64() % 64);
                }
                assert_eq!(
                    verdict(&shuffled) == Verdict::Linearizable,
                    want == Verdict::Linearizable,
                    "seed {seed}"
                );
            }
        }
    }
}

/// A linearizable history from `clients` clients of one correct database:
/// each call takes effect, on the model, at a point between its invocation
/// and its reply. With `lossy`, one call in 50 gets no reply, executed or
/// not; an executed one keeps its hint, as the simulator learns it from the
/// group.
fn generate(seed: u64, calls: u64, clients: u32, lossy: bool) -> Vec<Call> {
    let catalog = catalog();
    let mut model = Model::new(&catalog);
    let mut workload = Workload::new(&catalog, seed);
    let mut random = SplitMix64(seed ^ 0x0047_454e);
    let mut h = History::default();
    // Per client: its open call, and its outcome and op once executed.
    type Open = Option<(CallId, Option<(Outcome, u64)>)>;
    let mut open: Vec<Open> = vec![None; clients as usize];
    let mut op = 0;
    let mut at = 0;
    while (h.calls().len() as u64) < calls || open.iter().any(Option::is_some) {
        at += 1;
        let c = random.next_u64() % u64::from(clients);
        let slot = &mut open[c as usize];
        let lost = lossy && random.next_u64().is_multiple_of(100);
        match slot.take() {
            None if (h.calls().len() as u64) < calls => {
                *slot = Some((h.invoke(c as u32, at, workload.next_op()), None));
            }
            None => {}
            Some((_, None)) if lost => {}
            Some((id, None)) => {
                op += 1;
                let outcome = model.apply(op, &h.calls()[id as usize].op);
                *slot = Some((id, Some((outcome, op))));
            }
            Some((id, Some((_, op)))) if lost => h.hint(id, op),
            Some((id, Some((outcome, op)))) => h.complete(id, at, outcome, op),
        }
    }
    h.calls().to_vec()
}

/// The history with the reply of its last acknowledged insert that stored
/// a row turned into a reply of a later read of that row that misses it.
fn lose_a_write(calls: &[Call]) -> Vec<Call> {
    let mut calls = calls.to_vec();
    let written = calls.iter().rposition(|c| {
        matches!((&c.op, c.reply.as_ref().map(|r| &r.outcome)),
            (Op::Insert { rows, .. }, Some(Outcome::Inserted(failed))) if failed.len() < rows.len())
    });
    let Some(w) = written else { return calls };
    let Op::Insert { rows, .. } = &calls[w].op else {
        unreachable!()
    };
    let Outcome::Inserted(failed) = &calls[w].reply.as_ref().unwrap().outcome else {
        unreachable!()
    };
    let stored = (0..rows.len())
        .find(|&i| failed.iter().all(|f| f.0 as usize != i))
        .unwrap();
    let key = rows[stored][..3].to_vec();
    let last = calls
        .iter()
        .map(|c| c.reply.as_ref().map_or(c.invoked, |r| r.completed))
        .max()
        .unwrap();
    calls.push(Call {
        client: 999,
        op: Op::Get {
            table: 0,
            keys: vec![key],
            columns: vec![3],
        },
        invoked: last + 1,
        at: last + 1,
        reply: Some(crate::history::Reply {
            completed: last + 2,
            at: last + 2,
            outcome: got(None),
        }),
        hint: Some(u64::MAX),
    });
    calls
}

#[test]
fn generated_histories_are_linearizable_and_a_lost_write_is_found() {
    for seed in 0..20 {
        let calls = generate(seed, 200, 4, true);
        assert_eq!(
            check(&catalog(), &calls).map_err(|v| v.to_string()),
            Ok(()),
            "seed {seed}"
        );
        let broken = lose_a_write(&calls);
        if broken.len() > calls.len() {
            assert!(check(&catalog(), &broken).is_err(), "seed {seed}");
        }
    }
}

#[test]
fn the_report_names_the_call_that_cannot_be_placed_and_a_minimised_history() {
    let calls = lose_a_write(&generate(3, 1_000, 4, true));
    let violation = check(&catalog(), &calls).expect_err("a lost write");
    let last = calls.len() as CallId - 1;
    let verdict = violation.verdict;
    assert!(
        matches!(verdict, Verdict::Not { blocked, .. } if blocked == last),
        "{verdict:?}"
    );
    assert_eq!(violation.blocked.as_ref().map(|b| b.0), Some(last));
    // The minimised history still fails at the read, and is far shorter.
    let minimised = &violation.minimised;
    assert!(
        matches!(search(&catalog(), minimised), Verdict::Not { blocked, .. } if blocked == last)
    );
    assert!(minimised.iter().any(|(id, _)| *id == last));
    assert!(minimised.len() < 50, "{} calls", minimised.len());
    let report = violation.to_string();
    println!("{report}");
    assert!(report.contains("the first call that cannot be placed is"));
    assert!(report.contains(&format!("#{last} client 999")));
    assert!(report.contains(&format!("minimised history, {} calls", minimised.len())));
}

/// The gate: a history of 100,000 calls from 100 clients is checked in
/// under 60 seconds.
#[test]
fn a_history_of_100000_calls_from_100_clients_is_checked_in_under_a_minute() {
    let calls = generate(7, 100_000, 100, true);
    let open = calls.iter().filter(|c| c.reply.is_none()).count();
    let start = std::time::Instant::now();
    let result = check(&catalog(), &calls);
    let elapsed = start.elapsed();
    println!("100000 calls, {open} open: checked in {elapsed:?}");
    assert_eq!(result.map_err(|v| v.to_string()), Ok(()));
    assert!(open > 100, "the history has calls with no reply");
    assert!(elapsed.as_secs() < 60, "{elapsed:?}");
}
