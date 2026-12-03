//! The checkpoint sequence of a shard (document 01 section 7), in steps the
//! caller runs as its slices allow; it does no I/O itself.
//!
//! [`Checkpoint::start`] starts the manifest's checkpoint and then the free
//! set's, which freezes the set. Each [`Checkpoint::step`] then asks for one
//! thing: the write of one block it encoded (the manifest's log blocks,
//! then the free set's chain from its last block to its first), then a
//! sync, then the superblock update that names them. The caller hands back
//! each block's reference with [`Checkpoint::written`], reports the sync
//! with [`Checkpoint::synced`] once every write it was asked for has
//! completed and an fsync after them has, and reports the superblock update
//! finished with [`Checkpoint::committed`], which makes the blocks released
//! before the checkpoint free. So the superblock never names a block that is
//! not durable, and a block the previous checkpoint names is not reused
//! before the new one is committed.
//!
//! A step encodes at most one block. Starting costs a pass over the
//! manifest's live parts, which counts the blocks a rewrite of its log would
//! take, and committing a pass over the free set's words.

use granite_storage::free_set::FreeSet;
use granite_storage::grid::{BlockType, Reference};
use granite_storage::growth::NoSpace;
use granite_storage::superblock;

use crate::manifest::Manifest;

/// What the next step of a checkpoint asks of the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Io {
    /// Write the block encoded into the content to this address, of this
    /// type, and hand its reference to [`Checkpoint::written`].
    Write(u64, BlockType),
    /// Wait for every write asked for, fsync, then call
    /// [`Checkpoint::synced`].
    Sync,
    /// Update the superblock with these references and the checkpoint's
    /// op, then call [`Checkpoint::committed`].
    Superblock(superblock::Checkpoint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// Blocks are left to encode, or the sync is next.
    Blocks,
    /// A block of this type is encoded and not yet written.
    Encoded(BlockType),
    Syncing,
    /// Every block is durable; the superblock update is next.
    Synced,
    Committing,
    Committed,
}

/// A checkpoint in progress.
pub struct Checkpoint {
    /// Blocks of the manifest's log, and of the free set's chain, still to
    /// encode. The chain is encoded from its last block.
    manifest: usize,
    set: usize,
    /// The free set block written last: the next of the one before it, and
    /// at the end the chain's first.
    next: Reference,
    stage: Stage,
}

impl Checkpoint {
    /// Starts the checkpoint: the manifest takes the blocks of its changes
    /// from `set`, then `set` releases its previous encoding, takes the
    /// blocks of the new one and is frozen until [`Checkpoint::committed`].
    /// Every flush and compaction must be finished or installed, so that no
    /// reservation spans the checkpoint. Returns [`NoSpace`] and changes
    /// nothing when the manifest's blocks do not fit.
    pub fn start(manifest: &mut Manifest, set: &mut FreeSet) -> Result<Checkpoint, NoSpace> {
        let manifest = manifest.checkpoint(set)?;
        Ok(Checkpoint {
            manifest,
            set: set.checkpoint(),
            next: Reference::default(),
            stage: Stage::Blocks,
        })
    }

    /// The next step: a block encoded into `content`, the block after its
    /// grid header, to write; the sync; the superblock update; or `None`
    /// once the checkpoint is committed. Each step but the last must be
    /// reported done before the next.
    pub fn step(
        &mut self,
        manifest: &mut Manifest,
        set: &FreeSet,
        content: &mut [u8],
    ) -> Option<Io> {
        match self.stage {
            Stage::Blocks if self.manifest > 0 => {
                self.stage = Stage::Encoded(BlockType::Manifest);
                Some(Io::Write(manifest.encode(content), BlockType::Manifest))
            }
            Stage::Blocks if self.set > 0 => {
                self.stage = Stage::Encoded(BlockType::FreeSet);
                let address = set.encode(self.set - 1, self.next, content);
                Some(Io::Write(address, BlockType::FreeSet))
            }
            Stage::Blocks => {
                self.stage = Stage::Syncing;
                Some(Io::Sync)
            }
            Stage::Synced => {
                self.stage = Stage::Committing;
                Some(Io::Superblock(superblock::Checkpoint {
                    manifest: manifest.root(),
                    free_set: self.next,
                    // shortcut: no client-session table yet (document 01
                    // section 7, step 2); it comes with the sessions' tree.
                    client_sessions: Reference::default(),
                }))
            }
            Stage::Committed => None,
            stage => panic!("the last step is not done: {stage:?}"),
        }
    }

    /// The block the last step encoded was handed to the grid, which
    /// returned `reference`.
    pub fn written(&mut self, manifest: &mut Manifest, reference: Reference) {
        match self.stage {
            Stage::Encoded(BlockType::Manifest) => {
                manifest.written(reference);
                self.manifest -= 1;
            }
            Stage::Encoded(BlockType::FreeSet) => {
                self.next = reference;
                self.set -= 1;
            }
            stage => panic!("no block is encoded: {stage:?}"),
        }
        self.stage = Stage::Blocks;
    }

    /// Every block written is durable.
    pub fn synced(&mut self) {
        assert_eq!(self.stage, Stage::Syncing, "a sync was asked for");
        self.stage = Stage::Synced;
    }

    /// The superblock names the checkpoint: the blocks released before it
    /// are free.
    pub fn committed(&mut self, set: &mut FreeSet) {
        assert_eq!(self.stage, Stage::Committing, "a commit was asked for");
        set.checkpoint_durable();
        self.stage = Stage::Committed;
    }
}

#[cfg(test)]
mod tests {
    use granite_storage::grid::{BLOCK_SIZE, HEADER_SIZE};

    use super::*;
    use crate::manifest::Part;
    use crate::tree::tests::{free_set, sum};

    fn part(address: u64) -> Part {
        Part {
            tree: 0,
            level: 0,
            key_min: vec![1],
            key_max: vec![2],
            timestamp_min: address,
            timestamp_max: address,
            size: 1,
            header: Reference {
                address,
                checksum: 7,
            },
        }
    }

    /// Runs a checkpoint, returning the steps it asked for.
    fn run(manifest: &mut Manifest, set: &mut FreeSet) -> Vec<Io> {
        let mut checkpoint = Checkpoint::start(manifest, set).expect("room");
        let mut steps = Vec::new();
        let mut content = vec![0; BLOCK_SIZE - HEADER_SIZE];
        while let Some(io) = checkpoint.step(manifest, set, &mut content) {
            steps.push(io);
            match io {
                Io::Write(address, _) => {
                    let checksum = sum(&content);
                    checkpoint.written(manifest, Reference { address, checksum });
                }
                Io::Sync => checkpoint.synced(),
                Io::Superblock(_) => checkpoint.committed(set),
            }
        }
        steps
    }

    #[test]
    fn blocks_then_sync_then_superblock_then_released_blocks_free() {
        let mut set = free_set();
        let mut manifest = Manifest::new(10);
        let released = set.acquire().unwrap();
        manifest.add(part(released)).unwrap();
        let first = run(&mut manifest, &mut set);
        let [
            Io::Write(log, BlockType::Manifest),
            Io::Write(chain, BlockType::FreeSet),
            Io::Sync,
            Io::Superblock(roots),
        ] = first[..]
        else {
            panic!("{first:?}");
        };
        assert_eq!(
            (roots.manifest, roots.free_set.address),
            (manifest.root(), chain)
        );
        assert_eq!(manifest.blocks(), [log]);

        // Released before the second checkpoint: free only once it commits.
        manifest.remove(&part(released));
        set.release(released);
        let mut checkpoint = Checkpoint::start(&mut manifest, &mut set).unwrap();
        let mut content = vec![0; BLOCK_SIZE - HEADER_SIZE];
        loop {
            match checkpoint.step(&mut manifest, &set, &mut content).unwrap() {
                Io::Write(address, _) => checkpoint.written(
                    &mut manifest,
                    Reference {
                        address,
                        checksum: sum(&content),
                    },
                ),
                Io::Sync => checkpoint.synced(),
                Io::Superblock(roots) => {
                    assert!(set.is_acquired(released), "held until the commit");
                    assert!(set.is_acquired(chain), "the last encoding too");
                    assert_ne!(roots.free_set.address, chain);
                    checkpoint.committed(&mut set);
                    break;
                }
            }
        }
        assert!(checkpoint.step(&mut manifest, &set, &mut content).is_none());
        assert!(!set.is_acquired(released) && !set.is_acquired(chain));
    }

    #[test]
    #[should_panic(expected = "the last step is not done")]
    fn a_step_waits_for_the_last() {
        let mut set = free_set();
        let mut manifest = Manifest::new(10);
        let mut checkpoint = Checkpoint::start(&mut manifest, &mut set).unwrap();
        let mut content = vec![0; BLOCK_SIZE - HEADER_SIZE];
        assert!(matches!(
            checkpoint.step(&mut manifest, &set, &mut content),
            Some(Io::Write(_, BlockType::FreeSet))
        ));
        checkpoint.step(&mut manifest, &set, &mut content);
    }
}
