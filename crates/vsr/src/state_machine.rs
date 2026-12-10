//! The interface between the replica and what it replicates (document 02
//! section 3): execution is a pure function of the state and the committed
//! op.

use granite_base::header::Operation;
use granite_storage::grid::{BlockType, Reference};

/// What a group replicates. The replica calls [`StateMachine::execute`] for
/// each committed op, in op order, on every replica.
///
/// The signature is the whole interface: (op, timestamp, operation, body),
/// and a buffer for the reply. It takes no `Io`, no replica, no view and no
/// clock, so an implementation cannot observe which replica it runs on, in
/// which view, or when; the `tests` module pins the signature.
pub trait StateMachine {
    /// Executes committed op `op`, assigned `timestamp` by its primary,
    /// writes the reply into the start of `reply` and returns its length.
    /// Event `i` of the body has timestamp `timestamp + i`; the next op's
    /// timestamp is past them all (invariant 5).
    fn execute(
        &mut self,
        op: u64,
        timestamp: u64,
        operation: Operation,
        body: &[u8],
        reply: &mut [u8],
    ) -> u32;

    /// The events in a body of `operation`, each of which takes its own
    /// timestamp: the batch size of document 02 section 6. An op takes at
    /// least one timestamp, whatever this says.
    fn events(&self, operation: Operation, body: &[u8]) -> u64;

    /// The grid block that executing the last op writes, if any: its
    /// content goes into `block` after the block header, and it returns
    /// the block's address and type. The replica writes it, and executes
    /// no further op until it hands the block's reference to
    /// [`StateMachine::written`]. What `execute` does may not depend on
    /// when that is.
    // shortcut: one block per op, written whole before the next op; the
    // forest's flush and compaction (T2.3.1) write many, paced by beats.
    fn write(&mut self, _block: &mut [u8]) -> Option<(u64, BlockType)> {
        None
    }

    /// The block [`StateMachine::write`] asked for is written: `reference`.
    fn written(&mut self, _reference: Reference) {}

    /// At a checkpoint op, once the op's own block is written: the block
    /// that roots the state, its content into `block` after the block
    /// header; returns its address and type. The replica writes it, hands
    /// its reference to [`StateMachine::written`], and names it in the
    /// superblock as the checkpoint's manifest reference (document 01
    /// section 7). `None` for a state with nothing to restore.
    // shortcut: one root block, which the state fills whole; the forest's
    // checkpoint (T2.3.1) writes its manifest log and free set in steps.
    fn checkpoint(&mut self, _block: &mut [u8]) -> Option<(u64, BlockType)> {
        None
    }

    /// Replaces the state with that of the checkpoint at op `op`, whose root
    /// block is `root` with `content` after the block header: the state as
    /// after executing every op up to `op`. A replica restarted from that
    /// checkpoint, or one that adopted it by state sync, calls it before it
    /// executes op `op + 1`; the blocks the state then names may still be
    /// missing from the grid, and the replica reads them all, repairing
    /// those it lacks, before it executes again.
    fn restore(&mut self, _op: u64, _root: Reference, _content: &[u8]) {}

    /// Blocks the state holds in the grid, for the scrubber (T2.2.6).
    // shortcut: a flat list of the state's blocks; the forest's (T2.3.1)
    // is a tour of its manifest that reads part headers to find the rest.
    fn blocks(&self) -> u64 {
        0
    }

    /// Block `index` of [`StateMachine::blocks`], in an order the state
    /// fixes, and its type.
    fn block(&self, _index: u64) -> (Reference, BlockType) {
        unreachable!("a state with blocks names them")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Noop;

    impl StateMachine for Noop {
        fn execute(&mut self, _: u64, _: u64, _: Operation, _: &[u8], _: &mut [u8]) -> u32 {
            0
        }

        fn events(&self, _: Operation, _: &[u8]) -> u64 {
            1
        }
    }

    /// The whole signature; nothing else reaches `execute`.
    type Execute = fn(&mut Noop, u64, u64, Operation, &[u8], &mut [u8]) -> u32;

    /// Fails to compile if `execute` gains a parameter, such as the view, the
    /// replica index or a clock.
    #[test]
    fn the_signature_is_op_timestamp_operation_and_body() {
        let execute: Execute = <Noop as StateMachine>::execute;
        assert_eq!(execute(&mut Noop, 1, 2, Operation::None, &[], &mut []), 0);
    }
}
