use thiserror::Error;

use crate::{
    db::{self, IncompatibleVersion},
    types::Txid,
};

#[derive(Debug, Error)]
#[error("nullifier already used by tx ({conflicts_with})")]
pub struct NullifierDoubleSpent {
    pub conflicts_with: Txid,
}

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    IncompatibleVersion(#[from] IncompatibleVersion),
}

db::impl_from_db_errors!(Error);
