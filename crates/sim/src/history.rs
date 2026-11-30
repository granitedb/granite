//! Client histories (document 06 section 1, "Checkers"): what each client
//! asked a group and what it was told, in the order the simulator saw it.
//!
//! A call is invoked, and later completed with its outcome, or never: a
//! client that gives up on a call, or crashes, leaves it open, and the
//! checker treats an open call as possibly executed. Invocations and
//! completions share one sequence of positions, so that a call completed
//! at a position before another's invocation precedes it in real time.
//!
//! A call may carry a hint: where the group says the call took effect, its
//! op number or commit timestamp, from its reply or, for an open call, from
//! whatever else the recorder knows. The checker uses it only to order its
//! search (crate::linearizability).

use crate::model::{Op, Outcome};

/// A call's index in its history.
pub type CallId = u32;

#[derive(Clone, Debug)]
pub struct Call {
    pub client: u32,
    pub op: Op,
    /// The invocation's position in the history.
    pub invoked: u64,
    /// Virtual time of the invocation, in nanoseconds.
    pub at: u64,
    /// `None` while the call is open.
    pub reply: Option<Reply>,
    /// The op number or commit timestamp the call took effect at, if known.
    pub hint: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct Reply {
    /// The completion's position in the history.
    pub completed: u64,
    /// Virtual time of the completion, in nanoseconds.
    pub at: u64,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, Default)]
pub struct History {
    calls: Vec<Call>,
    /// Positions handed out so far.
    events: u64,
}

impl History {
    /// Records that `client` invoked `op` at virtual time `at`.
    pub fn invoke(&mut self, client: u32, at: u64, op: Op) -> CallId {
        let id = CallId::try_from(self.calls.len()).expect("fewer than 2^32 calls");
        self.calls.push(Call {
            client,
            op,
            invoked: self.events,
            at,
            reply: None,
            hint: None,
        });
        self.events += 1;
        id
    }

    /// Records the reply to the open call `id`, which names `hint`.
    pub fn complete(&mut self, id: CallId, at: u64, outcome: Outcome, hint: u64) {
        let call = &mut self.calls[id as usize];
        assert!(call.reply.is_none(), "call {id} completes once");
        assert!(at >= call.at, "a reply follows its invocation");
        call.reply = Some(Reply {
            completed: self.events,
            at,
            outcome,
        });
        call.hint = Some(hint);
        self.events += 1;
    }

    /// Records where call `id` took effect, learnt other than from a reply.
    pub fn hint(&mut self, id: CallId, hint: u64) {
        self.calls[id as usize].hint = Some(hint);
    }

    /// Every call, in invocation order.
    pub fn calls(&self) -> &[Call] {
        &self.calls
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Duplicate;

    fn get() -> Op {
        Op::Get {
            table: 0,
            keys: Vec::new(),
            columns: Vec::new(),
        }
    }

    #[test]
    fn invocations_and_completions_share_one_order() {
        let mut h = History::default();
        let a = h.invoke(1, 10, get());
        let b = h.invoke(2, 10, get());
        h.complete(b, 12, Outcome::Got(Vec::new()), 7);
        let c = h.invoke(2, 13, get());
        h.complete(
            a,
            20,
            Outcome::Inserted(vec![(0, Duplicate::ExistsIdentical)]),
            9,
        );
        let calls = h.calls().to_vec();
        assert_eq!((a, b, c), (0, 1, 2));
        assert_eq!(
            calls.iter().map(|c| c.invoked).collect::<Vec<_>>(),
            [0, 1, 3]
        );
        let reply = |i: usize| {
            calls[i]
                .reply
                .as_ref()
                .map(|r| (r.completed, r.at, calls[i].hint))
        };
        assert_eq!(reply(0), Some((4, 20, Some(9))));
        assert_eq!(reply(1), Some((2, 12, Some(7))));
        // Call c never returns: it stays open, with a hint learnt elsewhere.
        assert_eq!(reply(2), None);
        h.hint(c, 8);
        assert_eq!(h.calls()[2].hint, Some(8));
        // b completed before c was invoked; a and c overlap.
        assert!(calls[1].reply.as_ref().unwrap().completed < calls[2].invoked);
        assert!(calls[0].reply.as_ref().unwrap().completed > calls[2].invoked);
    }

    #[test]
    #[should_panic(expected = "completes once")]
    fn a_call_completes_once() {
        let mut h = History::default();
        let a = h.invoke(1, 0, get());
        h.complete(a, 1, Outcome::Got(Vec::new()), 1);
        h.complete(a, 2, Outcome::Got(Vec::new()), 1);
    }
}
