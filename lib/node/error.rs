use thiserror::Error;

use crate::{
    chain,
    db::{self},
    net,
};

#[derive(Debug, Error)]
pub enum Error {
    #[error("blockchain error")]
    Chain(#[from] Box<chain::Error>),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error("I/O error")]
    Io(#[from] std::io::Error),
    #[error("Failed to execute task to completion")]
    Join(#[from] tokio::task::JoinError),
    #[error("net error")]
    Net(#[from] Box<net::Error>),
    #[error("peer info stream closed")]
    PeerInfoRxClosed,
}

db::impl_from_db_errors!(Error);

impl From<chain::Error> for Error {
    fn from(err: chain::Error) -> Self {
        Self::Chain(Box::new(err))
    }
}

impl From<net::Error> for Error {
    fn from(err: net::Error) -> Self {
        Self::Net(Box::new(err))
    }
}
