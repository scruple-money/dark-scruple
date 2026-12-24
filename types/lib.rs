use borsh::BorshSerialize;
use serde::{Deserialize, Serialize};

mod address;
pub use address::{Bech32mDecodeError, ShieldedAddress};
mod amount;
pub use amount::{Amount, GRAINS_PER_COIN, ParseAmountError, TICKER};
pub mod authorization;
pub mod block;
pub use block::{AuxProof, Block, Body, Coinbase, Header, MainRef};
pub mod error;
pub use error::{
    AmountOverflow as AmountOverflowError, Authorization as AuthorizationError,
    ComputeFee as ComputeFeeError,
};
pub mod hashes;
pub use hashes::{
    BlockHash, Hash, HeaderHash, MainBlockHash, MerkleRoot,
    PendingWithdrawalId, Txid, hash,
};
mod main_block;
pub use main_block::{
    Deposit, DepositAddress, MainBlock, ParseScrupleAddressError, Payout,
    PendingWithdrawal, ScrupleAddress,
};
pub mod net;
pub mod orchard;
pub mod program;
pub mod schema;
pub mod transaction;
pub use transaction::{
    MIN_WITHDRAWAL_PAYOUT, Transaction, UnsignedTransaction, Withdrawal,
};
mod util;
pub mod wallet;

/// Scruple network that the chain is pegged to and merge-mined with
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
#[cfg_attr(
    feature = "clap",
    derive(clap::ValueEnum, strum::Display),
    strum(serialize_all = "lowercase")
)]
pub enum Network {
    Devnet,
    #[default]
    Mainnet,
    Testnet,
}

impl From<Network> for scruple::params::Network {
    fn from(network: Network) -> Self {
        match network {
            Network::Devnet => Self::Devnet,
            Network::Mainnet => Self::Mainnet,
            Network::Testnet => Self::Testnet,
        }
    }
}

/// Semver-compatible version
#[derive(
    BorshSerialize,
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
pub struct Version {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl std::fmt::Display for Version {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl From<semver::Version> for Version {
    fn from(version: semver::Version) -> Self {
        let semver::Version {
            major,
            minor,
            patch,
            pre: _,
            build: _,
        } = version;
        Self {
            major,
            minor,
            patch,
        }
    }
}
