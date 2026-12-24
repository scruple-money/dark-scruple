use thiserror::Error;

use crate::{
    chain,
    db::{self, IncompatibleVersion},
    types::{AmountOverflowError, BlockHash, Txid, orchard},
};

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    AmountOverflow(#[from] AmountOverflowError),
    #[error("failed to read the blockchain")]
    Chain(#[source] Box<chain::Error>),
    #[error("Error creating orchard note commitments DBs")]
    CreateOrchardNoteCommitmentsDb(#[from] orchard::CreateShardTreeDbError),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    IncompatibleVersion(#[from] IncompatibleVersion),
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error(
        "wallet does not have a seed (set with RPC `set-seed-from-mnemonic`)"
    )]
    NoSeed,
    #[error(
        "not enough funds; notes can be spent once {} more blocks were mined",
        super::ANCHOR_DEPTH
    )]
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
    #[error("too many addresses")]
    TooManyAddresses,
    #[error("zip32 error")]
    Zip32(#[from] ::orchard::zip32::Error),
}

db::impl_from_db_errors!(Error);

impl<E> From<E> for Error
where
    chain::Error: From<E>,
    E: ChainError,
{
    fn from(err: E) -> Self {
        Self::Chain(Box::new(err.into()))
    }
}

/// Errors of the node, as opposed to those of the wallet's own database
pub trait ChainError {}

impl ChainError for chain::Error {}
impl ChainError for crate::archive::Error {}
impl ChainError for crate::mempool::Error {}
impl ChainError for crate::state::Error {}
