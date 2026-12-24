use thiserror::Error;

use super::{
    MAX_STANDARD_PAYLOAD_ITEM_SIZE, MAX_STANDARD_PAYLOAD_ITEMS,
    MAX_STANDARD_PROGRAM_SIZE,
};
use crate::{
    db::{self, IncompatibleVersion},
    types::{Amount, Txid},
};

/// Why the mempool does not accept a valid transaction
#[derive(Debug, Error)]
pub enum Rejected {
    #[error("fee of {fee} is below the relay minimum of {minimum}")]
    MinRelayFee { fee: Amount, minimum: Amount },
    #[error(
        "fee of {fee} must be higher than the {conflicting} paid by \
         transactions that spend the same notes"
    )]
    ReplacementFee { fee: Amount, conflicting: Amount },
    #[error("fee rate must be higher than that of tx {conflicts_with}")]
    ReplacementFeeRate { conflicts_with: Txid },
    #[error(
        "withdrawal cannot replace tx {conflicts_with} until blocks can \
         include withdrawals again"
    )]
    WithdrawalsClosed { conflicts_with: Txid },
    #[error(
        "program uses an opcode that is reserved for future soft forks, or \
         cannot be decoded"
    )]
    ReservedOpcode,
    #[error(
        "program is {size} bytes, the relay maximum is \
         {MAX_STANDARD_PROGRAM_SIZE}"
    )]
    ProgramSize { size: usize },
    #[error(
        "payload exceeds the relay maximum of {MAX_STANDARD_PAYLOAD_ITEMS} \
         items of {MAX_STANDARD_PAYLOAD_ITEM_SIZE} bytes"
    )]
    PayloadSize,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    IncompatibleVersion(#[from] IncompatibleVersion),
}

db::impl_from_db_errors!(Error);
