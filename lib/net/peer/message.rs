//! P2P message types

use std::num::NonZeroUsize;

use serde::{Deserialize, Serialize};

use crate::{
    chain::Tip,
    consensus::MAX_BODY_SIZE,
    types::{Block, BlockHash, Network, Transaction, Version},
};

pub const MAGIC_BYTES_LEN: usize = 4;

pub type MagicBytes = [u8; MAGIC_BYTES_LEN];

// First 4 bytes are the US-TTY (LSB Right) Baudot–Murray code for "ZSIDE".
// The least significant bits of the 4th byte encode the network
// identifier and the drivechain slot.
pub const fn magic_bytes(network: Network, slot: u8) -> MagicBytes {
    let network_identifier = match network {
        Network::Devnet => 0b00,
        Network::Testnet => 0b01,
        Network::Mainnet => 0b10,
    };
    [
        0b1000_1101,
        0b0001_1001,
        0b_0010_1000,
        // The last letter leaves 7 bits unused
        ((slot & 0b111) << 2) | network_identifier,
    ]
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
