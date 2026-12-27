use thiserror::Error;

use crate::{
    db::{self, IncompatibleVersion},
    types::{AmountOverflowError, BlockHash, Txid, orchard},
};

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    AmountOverflow(#[from] AmountOverflowError),
    #[error("Error creating orchard note commitments DBs")]
    CreateOrchardNoteCommitmentsDb(#[from] orchard::CreateShardTreeDbError),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    IncompatibleVersion(#[from] IncompatibleVersion),
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error(
        "wallet does not have a seed (set with `wallet set-seed-from-mnemonic`)"
    )]
    NoSeed,
    #[error("not enough funds")]
    NotEnoughFunds,
    #[error("tx {0} is not in the mempool, or does not spend our notes")]
    NotReplaceable(Txid),
    #[error("Orchard bundle builder error")]
    OrchardBuilder(#[from] orchard::BuildError),
    #[error("Orchard output error")]
    OrchardOutput(#[from] orchard::OutputError),
    #[error("Orchard ShardTree error")]
    OrchardShardTree(#[from] orchard::ShardTreeError),
    #[error(
        "Failed to truncate orchard shard tree to checkpoint `{checkpoint:?}`"
    )]
    OrchardShardTreeTruncate { checkpoint: Option<BlockHash> },
    #[error("Orchard ShardTreeStore error")]
    OrchardShardTreeStore(#[from] orchard::ShardTreeStoreError),
    #[error("the node credited a deposit that does not have a note")]
    InvalidDeposit,
    #[error("invalid full viewing key")]
    InvalidFullViewingKey,
    #[error("cannot prepare a transaction for external signing")]
    ExternalSigning(#[from] orchard::ExternalSigningError),
    #[error("Orchard spend error")]
    OrchardSpend(#[from] orchard::SpendError),
    #[error("failed to parse mnemonic seed phrase")]
    ParseMnemonic(#[source] bip39::ErrorKind),
    #[error("this wallet did not create tx {0}, so what it pays is unknown")]
    NotOurs(Txid),
    #[error("seed has already been set")]
    SeedAlreadyExists,
    #[error("failed to read the blockchain")]
    Source(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("too many addresses")]
    TooManyAddresses,
    #[error("zip32 error")]
    Zip32(#[from] ::orchard::zip32::Error),
}

db::impl_from_db_errors!(Error);
