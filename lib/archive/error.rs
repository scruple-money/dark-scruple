use thiserror::Error;

use crate::{
    db::{self, IncompatibleVersion},
    types::BlockHash,
};

#[derive(Debug, Error)]
pub enum Error {
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(transparent)]
    IncompatibleVersion(#[from] IncompatibleVersion),
    #[error("no header with hash {0}")]
    NoHeader(BlockHash),
    #[error("no body for block {0}")]
    NoBody(BlockHash),
    #[error("invalid target in header of block {0}")]
    InvalidTarget(BlockHash),
}

db::impl_from_db_errors!(Error);
