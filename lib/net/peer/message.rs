//! P2P message types

use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use crate::{
    chain::Tip,
    consensus::MAX_BODY_SIZE,
    types::{Block, BlockHash, Hash, Transaction, Version},
};

pub const MAGIC_BYTES_LEN: usize = 4;

pub type MagicBytes = [u8; MAGIC_BYTES_LEN];

/// Peers of different chains must not talk to each other
pub fn magic_bytes(chain_id: &Hash) -> MagicBytes {
    let [a, b, c, d, ..] = *chain_id;
    [a, b, c, d]
}

/// Sent regularly, and whenever the tip changes
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Heartbeat {
    pub version: Version,
    /// The work is only a claim, until the blocks are verified
    pub tip: Option<Tip>,
}

/// Maximum number of block hashes in a locator. A locator grows with the
/// logarithm of the height, so honest peers never need more.
pub const MAX_LOCATOR_LEN: usize = 64;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Request {
    /// Does not have a response
    Heartbeat(Heartbeat),
    /// Request the blocks that come after the first hash in the locator that
    /// is in the peer's active chain
    GetBlocks {
        locator: Vec<BlockHash>,
    },
    PushTransaction(Box<Transaction>),
}

impl Request {
    /// Limit bytes to read in a response to a request.
    /// `None` if there is no response.
    pub const fn read_response_limit(&self) -> Option<NonZeroUsize> {
        match self {
            Self::Heartbeat(_) => None,
            // The last block may exceed the size at which the peer stops
            // adding blocks. Leave room for encoding overhead.
            Self::GetBlocks { .. } => NonZeroUsize::new(3 * MAX_BODY_SIZE),
            Self::PushTransaction(_) => NonZeroUsize::new(16),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub enum Response {
    /// Oldest first. Empty if there are no blocks after the locator.
    Blocks(Vec<Block>),
    TransactionAccepted,
    TransactionRejected,
}
