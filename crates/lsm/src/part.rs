//! The parts a tree writes are of the part format of document 01 section 4
//! (`granite_columnar::part`). This module holds what the tree adds to it:
//! the id each part's blocks are bound to ([`id`]), and the rewrite of a
//! part's header when its other blocks are copied to other addresses
//! ([`relocate`]).
//!
//! A block of a part but its header is a part block of the grid: its header
//! holds the part's id and the block's number, not its address. Only the
//! header block holds grid addresses, so a part copied to other addresses
//! needs only its header rewritten.

use granite_base::checksum::checksum;
use granite_columnar::part::{Error, Header};

/// The id of output part `ordinal`, from 0, of level `level` that tree
/// `tree` starts writing at `op`: a flush (level 0, ordinal 0) or a
/// compaction. No two parts a shard writes have the same (tree, op, level,
/// ordinal), and replaying the ops writes the same parts with the same ids,
/// so the id is the same on every replica and unique among the parts of the
/// grid that wrote them; a part moved from another grid keeps its id, which
/// may then equal one of this grid's. It is the low 64 bits of the checksum
/// of the four fields, little-endian.
pub fn id(tree: u32, op: u64, level: u8, ordinal: u32) -> u64 {
    let mut fields = [0; 17];
    fields[..4].copy_from_slice(&tree.to_le_bytes());
    fields[4..12].copy_from_slice(&op.to_le_bytes());
    fields[12] = level;
    fields[13..].copy_from_slice(&ordinal.to_le_bytes());
    checksum(&fields) as u64
}

/// Rewrites the header block `content` of a part whose other blocks were
/// copied, unchanged, to `addresses`, in their order: the only block of a
/// part that a move to other addresses rewrites (document 04 section 2).
/// The blocks keep their checksums, which do not depend on their place. A
/// header that breaks the part format is refused and left as it was.
pub fn relocate(content: &mut [u8], addresses: &[u64]) -> Result<(), Error> {
    let mut header = Header::decode(content)?;
    assert_eq!(header.blocks.len(), addresses.len(), "an address per block");
    for (reference, &address) in header.blocks.iter_mut().zip(addresses) {
        reference.address = address;
    }
    header.encode_into(content);
    Ok(())
}
