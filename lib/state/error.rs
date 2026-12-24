use thiserror::Error;

use crate::{
    db::{self, IncompatibleVersion},
    types::{
        Amount, AmountOverflowError, AuthorizationError, BlockHash,
        ComputeFeeError, Hash, MIN_WITHDRAWAL_PAYOUT, Txid,
        orchard::{self, Nullifier},
        program::Error as ProgramError,
    },
};

/// Why an anchor cannot be spent against
#[derive(Debug, Error)]
pub enum InvalidAnchor {
    #[error("The empty anchor is only allowed if spends are disabled")]
    Empty,
    #[error("Unknown anchor (`{0}`)")]
    Unknown(orchard::Anchor),
}

#[derive(Debug, Error)]
pub enum InvalidBundle {
    #[error(transparent)]
    Anchor(#[from] InvalidAnchor),
    #[error("nullifier spent already ({0:?})")]
    NullifierDoubleSpent(Nullifier),
}

/// Why a transaction cannot be included in the next block
#[derive(Debug, Error)]
pub enum InvalidTransaction {
    #[error(transparent)]
    Authorization(#[from] AuthorizationError),
    #[error(transparent)]
    Bundle(#[from] InvalidBundle),
    #[error(transparent)]
    Fee(#[from] ComputeFeeError),
    #[error("program is not satisfied")]
    Program(#[from] ProgramError),
    #[error("transaction is too large ({size} bytes)")]
    TooLarge { size: usize },
    #[error("scruple does not support the receiver's address version")]
    WithdrawalReceiver,
    #[error(
        "withdrawal payout {} is below the minimum of {}",
        .payout,
        MIN_WITHDRAWAL_PAYOUT
    )]
    WithdrawalPayout { payout: Amount },
}

impl From<InvalidAnchor> for InvalidTransaction {
    fn from(err: InvalidAnchor) -> Self {
        Self::Bundle(err.into())
    }
}

/// Why a block is invalid
#[derive(Debug, Error)]
pub enum InvalidBlock {
    #[error(transparent)]
    AmountOverflow(#[from] AmountOverflowError),
    #[error("invalid proof or signature")]
    Authorization(#[from] AuthorizationError),
    #[error("incorrect target ({bits:#010x}), expected {expected:#010x}")]
    Bits { bits: u32, expected: u32 },
    #[error("body is too large ({size} bytes)")]
    BodyTooLarge { size: usize },
    #[error("invalid coinbase")]
    CoinbaseBundle(#[source] InvalidBundle),
    #[error("coinbase must not spend notes")]
    CoinbaseSpends,
    #[error("coinbase must not destroy value")]
    CoinbaseNegative,
    #[error("coinbase creates {value}, but the fees are only {fees}")]
    CoinbaseValue { value: Amount, fees: Amount },
    #[error("incorrect height ({height}), expected {expected}")]
    Height { height: u32, expected: u32 },
    #[error("scruple reference is not a descendant of the parent's reference")]
    MainRef,
    #[error("header does not commit to the body")]
    MerkleRoot,
    #[error("note commitment tree is full")]
    NoteCommitmentTreeFull,
    #[error("header commits to the wrong note commitment tree root")]
    OrchardRoot,
    #[error("parent block {0} is invalid")]
    Parent(BlockHash),
    #[error("value leaves the shielded pool that never entered it")]
    PoolValue,
    #[error("time ({time}) is not after the ancestors' median ({median})")]
    Time { time: u64, median: u64 },
    #[error("the bundle contains the same withdrawal already ({0})")]
    WithdrawalDuplicate(Txid),
    #[error("more than one withdrawal in a block")]
    WithdrawalLimit,
    #[error("withdrawal {0} while another bundle is waiting to be paid")]
    WithdrawalsClosed(Txid),
    #[error("invalid transaction {txid}")]
    Transaction {
        txid: Txid,
        source: InvalidTransaction,
    },
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    IncompatibleVersion(#[from] IncompatibleVersion),
    #[error("invalid block")]
    InvalidBlock(#[from] InvalidBlock),
    #[error("block {} is not the tip", const_hex::encode(.0))]
    NotTip(Hash),
}

db::impl_from_db_errors!(Error);
