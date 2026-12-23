use thiserror::Error;

use crate::{chain, types::Version};

#[derive(Debug, Error)]
pub enum Send {
    #[error("connection already closed")]
    ClosedStream(#[from] quinn::ClosedStream),
    #[error("connection error")]
    Connection(#[from] quinn::ConnectionError),
    #[error("failed to serialize message")]
    SerializeMessage(#[source] bincode::Error),
    #[error("timed out")]
    Timeout,
    #[error("write error")]
    Write(#[from] quinn::WriteError),
}

#[derive(Debug, Error)]
pub enum Receive {
    #[error("received incorrect magic: {}", const_hex::encode(.0))]
    BadMagic(crate::net::peer::message::MagicBytes),
    #[error("connection error")]
    Connection(#[from] quinn::ConnectionError),
    #[error("failed to deserialize message")]
    DeserializeMessage(#[source] bincode::Error),
    #[error("failed to read magic bytes")]
    ReadMagic(#[source] quinn::ReadExactError),
    #[error("read to end error")]
    ReadToEnd(#[from] quinn::ReadToEndError),
    #[error("timed out")]
    Timeout,
}

#[derive(Debug, Error)]
#[must_use]
pub enum Error {
    #[error("blockchain error")]
    Chain(#[from] Box<chain::Error>),
    #[error("connection error")]
    Connection(#[from] quinn::ConnectionError),
    #[error("Heartbeat timeout")]
    HeartbeatTimeout,
    #[error(
        "peer version {version} is older than the minimum compatible version {}",
        crate::net::peer::MIN_PEER_VERSION
    )]
    IncompatibleVersion { version: Version },
    #[error("Failed to execute task to completion")]
    Join(#[from] tokio::task::JoinError),
    #[error("peer sent more than the maximum number of block hashes")]
    LocatorTooLong,
    #[error("failed to receive message from peer")]
    Receive(#[from] Receive),
    #[error("failed to send message to peer")]
    Send(#[from] Send),
    #[error("peer sent a response that does not match the request")]
    UnexpectedResponse,
}

impl From<chain::Error> for Error {
    fn from(err: chain::Error) -> Self {
        Self::Chain(Box::new(err))
    }
}

fn may_reconnect_after(err: &quinn::ConnectionError) -> bool {
    match err {
        quinn::ConnectionError::ApplicationClosed(_)
        | quinn::ConnectionError::CidsExhausted
        | quinn::ConnectionError::ConnectionClosed(_)
        | quinn::ConnectionError::LocallyClosed
        | quinn::ConnectionError::Reset
        | quinn::ConnectionError::TimedOut => true,
        quinn::ConnectionError::TransportError(_)
        | quinn::ConnectionError::VersionMismatch => false,
    }
}

impl Error {
    /// Whether the error is potentially recoverable by reconnecting.
    /// Does not imply anything regarding error fatality.
    pub fn may_reconnect(&self) -> bool {
        match self {
            Self::Chain(err) => !err.is_peer_fault(),
            Self::Connection(err)
            | Self::Send(Send::Connection(err))
            | Self::Receive(Receive::Connection(err)) => {
                may_reconnect_after(err)
            }
            Self::HeartbeatTimeout
            | Self::Join(_)
            | Self::Receive(
                Receive::ReadMagic(_)
                | Receive::ReadToEnd(_)
                | Receive::Timeout,
            )
            | Self::Send(_) => true,
            Self::IncompatibleVersion { .. }
            | Self::LocatorTooLong
            | Self::Receive(
                Receive::BadMagic(_) | Receive::DeserializeMessage(_),
            )
            | Self::UnexpectedResponse => false,
        }
    }

    /// The error, if this node cannot continue
    pub fn into_fatal(self) -> Result<Box<chain::Error>, Self> {
        match self {
            Self::Chain(err) if err.is_fatal() => Ok(err),
            err => Err(err),
        }
    }
}
