//! Connections to peers

use std::{
    net::SocketAddr,
    num::NonZeroUsize,
    sync::{
        Arc,
        atomic::{self, AtomicBool},
    },
};

use futures::channel::mpsc;
use quinn::{RecvStream, SendStream};
use serde::Serialize;
use tokio::{
    spawn,
    sync::Semaphore,
    task::JoinHandle,
    time::{Duration, timeout},
};

use crate::{
    chain::Chain,
    types::{
        Transaction, Version,
        net::{PeerConnectionStatus, ResolvedPeerAddress},
    },
    util::ErrorChain,
};

pub mod error;
pub mod message;
mod task;

pub use error::Error as ConnectionError;
use message::{Request, Response};
use task::ConnectionTask;
pub(in crate::net) use task::sync_permits;

/// Oldest peer version that follows the same consensus rules as this node.
/// 0.23.0 changed blocks and transactions, and how blocks are validated.
pub const MIN_PEER_VERSION: Version = Version {
    major: 0,
    minor: 23,
    patch: 0,
};

/// Info to send to the net task / node
#[must_use]
#[derive(Debug)]
pub enum Info {
    Error {
        err: ConnectionError,
        resolved_peer_addr: ResolvedPeerAddress,
    },
    /// The peer sent a transaction that was added to the mempool
    NewTransaction(Box<Transaction>),
}

/// Message from the net task / node to a connection task
#[derive(Clone, Debug)]
pub enum InternalMessage {
    PushTransaction(Box<Transaction>),
}

#[derive(Clone)]
pub struct Connection {
    pub(in crate::net) inner: quinn::Connection,
    pub magic_bytes: message::MagicBytes,
}

impl Connection {
    /// Limit for reading requests. The largest requests are transactions with
    /// many spends, which take about 3KB each.
    pub const READ_REQUEST_LIMIT: usize = 1024 * 1024;

    pub const HEARTBEAT_SEND_INTERVAL: Duration = Duration::from_secs(1);

    /// Allows for a busy peer, or a connection that is transferring blocks
    pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(30);

    pub const MIN_READ_RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);

    pub fn addr(&self) -> SocketAddr {
        self.inner.remote_address()
    }

    /// Timeout for reading a full response from a peer, scaled to the maximum
    /// permitted response size.
    /// Bounds the wait for an unresponsive peer while leaving ample time for a
    /// large but steadily-progressing response.
    const fn response_read_timeout(
        read_response_limit: NonZeroUsize,
    ) -> Duration {
        // Minimum sustained throughput, in bytes per second, that a peer
        // streaming a response body is expected to achieve.
        // Used to scale the response read timeout to `read_response_limit`, so
        // a large (up to 10MB) block response is given proportionally more
        // time. Deliberately conservative so a slow or congested link is not
        // aborted; a peer that stops making progress entirely still hits the
        // timeout.
        const MIN_READ_RESPONSE_THROUGHPUT: u64 = 64 * 1024;

        let body_allowance = Duration::from_secs(
            read_response_limit.get() as u64 / MIN_READ_RESPONSE_THROUGHPUT,
        );
        Self::MIN_READ_RESPONSE_TIMEOUT.saturating_add(body_allowance)
    }

    pub fn new(
        connection: quinn::Connection,
        magic_bytes: message::MagicBytes,
    ) -> Self {
        Self {
            inner: connection,
            magic_bytes,
        }
    }

    pub async fn from_connecting(
        connecting: quinn::Connecting,
        magic_bytes: message::MagicBytes,
    ) -> Result<Self, quinn::ConnectionError> {
        let addr = connecting.remote_address();
        tracing::trace!(%addr, "connecting to peer");
        let connection = connecting.await?;
        tracing::info!(%addr, "connected successfully to peer");
        Ok(Self {
            inner: connection,
            magic_bytes,
        })
    }

    /// Read a message, including the magic bytes that precede it
    async fn receive_message<T>(
        &self,
        recv: &mut RecvStream,
        limit: usize,
    ) -> Result<T, error::Receive>
    where
        T: serde::de::DeserializeOwned,
    {
        let mut magic_bytes = [0u8; message::MAGIC_BYTES_LEN];
        recv.read_exact(&mut magic_bytes)
            .await
            .map_err(error::Receive::ReadMagic)?;
        if magic_bytes != self.magic_bytes {
            return Err(error::Receive::BadMagic(magic_bytes));
        }
        let msg_bytes = recv.read_to_end(limit).await?;
        bincode::deserialize(&msg_bytes)
            .map_err(error::Receive::DeserializeMessage)
    }

    async fn send_message<T>(
        &self,
        send: &mut SendStream,
        message: &T,
    ) -> Result<(), error::Send>
    where
        T: Serialize,
    {
        let mut message_buf = self.magic_bytes.to_vec();
        bincode::serialize_into::<&mut Vec<_>, _>(&mut message_buf, message)
            .map_err(error::Send::SerializeMessage)?;
        send.write_all(&message_buf).await?;
        send.finish()?;
        Ok(())
    }

    async fn receive_request(
        &self,
    ) -> Result<(Request, SendStream), error::Receive> {
        let (send, mut recv) = self.inner.accept_bi().await?;
        let limit = Self::READ_REQUEST_LIMIT;
        // A peer must not be able to stall us by never finishing a request
        let request = timeout(
            Self::response_read_timeout(NonZeroUsize::new(limit).unwrap()),
            self.receive_message(&mut recv, limit),
        )
        .await
        .map_err(|_elapsed| error::Receive::Timeout)??;
        Ok((request, send))
    }

    /// Send a request, and wait for the response, if there is one
    async fn send_request(
        &self,
        request: &Request,
    ) -> Result<Option<Response>, ConnectionError> {
        let send = async {
            let (mut send, recv) = self.inner.open_bi().await?;
            self.send_message(&mut send, request).await?;
            Ok::<_, error::Send>(recv)
        };
        let limit = NonZeroUsize::new(Self::READ_REQUEST_LIMIT).unwrap();
        let mut recv = timeout(Self::response_read_timeout(limit), send)
            .await
            .map_err(|_elapsed| error::Send::Timeout)??;
        let Some(limit) = request.read_response_limit() else {
            return Ok(None);
        };
        // Bound the wait for a response so an unresponsive peer that holds the
        // bi-stream open cannot stall us indefinitely. The timeout scales with
        // the maximum response size, so a large response on a slow or
        // congested link is not aborted.
        let response = timeout(
            Self::response_read_timeout(limit),
            self.receive_message(&mut recv, limit.get() + 4),
        )
        .await
        .map_err(|_elapsed| error::Receive::Timeout)??;
        Ok(Some(response))
    }

    async fn send_response(
        &self,
        mut response_tx: SendStream,
        response: &Response,
    ) -> Result<(), error::Send> {
        let limit =
            NonZeroUsize::new(3 * crate::consensus::MAX_BODY_SIZE).unwrap();
        timeout(
            Self::response_read_timeout(limit),
            self.send_message(&mut response_tx, response),
        )
        .await
        .map_err(|_elapsed| error::Send::Timeout)?
    }
}

#[derive(Clone)]
pub struct ConnectionContext {
    pub chain: Chain,
    pub magic_bytes: message::MagicBytes,
    pub resolved_address: ResolvedPeerAddress,
    /// Limits the number of peers that provide blocks at the same time
    pub sync_permits: Arc<Semaphore>,
}

/// Used to make `bool` representation explicit and unique
#[repr(transparent)]
struct StatusRepr(bool);

impl From<StatusRepr> for PeerConnectionStatus {
    fn from(repr: StatusRepr) -> Self {
        let StatusRepr(repr) = repr;
        match repr {
            false => Self::Connecting,
            true => Self::Connected,
        }
    }
}

impl From<PeerConnectionStatus> for StatusRepr {
    fn from(status: PeerConnectionStatus) -> Self {
        match status {
            PeerConnectionStatus::Connecting => Self(false),
            PeerConnectionStatus::Connected => Self(true),
        }
    }
}

/// Atomic representation of [`PeerConnectionStatus`]
#[repr(transparent)]
pub(in crate::net) struct AtomicStatus {
    atomic_repr: AtomicBool,
}

impl AtomicStatus {
    #[inline(always)]
    fn load(&self, ordering: atomic::Ordering) -> StatusRepr {
        StatusRepr(self.atomic_repr.load(ordering))
    }

    #[inline(always)]
    fn store(&self, repr: StatusRepr, ordering: atomic::Ordering) {
        self.atomic_repr.store(repr.0, ordering)
    }
}

impl<T> From<T> for AtomicStatus
where
    StatusRepr: From<T>,
{
    #[inline(always)]
    fn from(value: T) -> Self {
        let StatusRepr(repr) = value.into();
        Self {
            atomic_repr: AtomicBool::new(repr),
        }
    }
}

/// Connection killed on drop
pub struct ConnectionHandle {
    task: JoinHandle<()>,
    /// Indicates that at least one message has been received successfully
    pub(in crate::net) received_msg_successfully: Arc<AtomicBool>,
    /// Atomic representation of [`PeerConnectionStatus`]
    pub(in crate::net) status: Arc<AtomicStatus>,
    /// `true` if this node dialed the peer, `false` if the peer connected
    /// to this node
    outbound: bool,
    /// Push messages from connection task / net task / node
    pub internal_message_tx: mpsc::UnboundedSender<InternalMessage>,
}

impl ConnectionHandle {
    pub fn connection_status(&self) -> PeerConnectionStatus {
        self.status.load(atomic::Ordering::SeqCst).into()
    }

    /// Indicates that at least one message has been received successfully
    pub fn received_msg_successfully(&self) -> bool {
        self.received_msg_successfully
            .load(atomic::Ordering::SeqCst)
    }

    /// `true` if this node dialed the peer, `false` if the peer connected
    /// to this node
    pub fn is_outbound(&self) -> bool {
        self.outbound
    }
}

impl Drop for ConnectionHandle {
    fn drop(&mut self) {
        self.task.abort()
    }
}

/// Handle an existing connection
pub fn handle(
    ctxt: ConnectionContext,
    connection: Connection,
) -> (ConnectionHandle, mpsc::UnboundedReceiver<Info>) {
    let addr = connection.addr();

    let (info_tx, info_rx) = mpsc::unbounded();
    let (internal_message_tx, internal_message_rx) = mpsc::unbounded();
    let received_msg_successfully = Arc::new(AtomicBool::new(false));
    let resolved_addr = ctxt.resolved_address.clone();
    let connection_task = {
        let info_tx = info_tx.clone();
        let received_msg_successfully = received_msg_successfully.clone();
        move || async move {
            let connection_task = ConnectionTask {
                connection,
                ctxt,
                info_tx,
                internal_message_rx,
                received_msg_successfully,
            };
            connection_task.run().await
        }
    };
    let task = spawn(async move {
        if let Err(err) = connection_task().await {
            tracing::error!(
                %addr,
                "connection task error, sending on info_tx: {:#}",
                ErrorChain::new(&err),
            );

            if let Err(send_error) = info_tx.unbounded_send(Info::Error {
                err,
                resolved_peer_addr: resolved_addr,
            }) && let Info::Error { err, .. } = send_error.into_inner()
            {
                tracing::warn!(
                    "Failed to send error to receiver: {:#}",
                    ErrorChain::new(&err),
                )
            }
        }
    });
    let status = PeerConnectionStatus::Connected;
    let connection_handle = ConnectionHandle {
        task,
        received_msg_successfully,
        status: Arc::new(AtomicStatus::from(status)),
        outbound: false,
        internal_message_tx,
    };
    (connection_handle, info_rx)
}

pub fn connect(
    connecting: quinn::Connecting,
    ctxt: ConnectionContext,
) -> (ConnectionHandle, mpsc::UnboundedReceiver<Info>) {
    let connection_status = PeerConnectionStatus::Connecting;
    let status = Arc::new(AtomicStatus::from(connection_status));
    let received_msg_successfully = Arc::new(AtomicBool::new(false));
    let (info_tx, info_rx) = mpsc::unbounded();
    let (internal_message_tx, internal_message_rx) = mpsc::unbounded();
    let resolved_address = ctxt.resolved_address.clone();
    let connection_task = {
        let received_msg_successfully = received_msg_successfully.clone();
        let status = status.clone();
        let info_tx = info_tx.clone();
        move || async move {
            let connection =
                Connection::from_connecting(connecting, ctxt.magic_bytes)
                    .await?;
            status.store(
                PeerConnectionStatus::Connected.into(),
                atomic::Ordering::SeqCst,
            );

            let connection_task = ConnectionTask {
                connection,
                ctxt,
                info_tx,
                internal_message_rx,
                received_msg_successfully,
            };
            connection_task.run().await
        }
    };
    let task = spawn(async move {
        if let Err(err) = connection_task().await
            && let Err(send_error) = info_tx.unbounded_send(Info::Error {
                err,
                resolved_peer_addr: resolved_address,
            })
            && let Info::Error { err, .. } = send_error.into_inner()
        {
            tracing::warn!(
                "Failed to send error to receiver: {:#}",
                ErrorChain::new(&err),
            )
        }
    });
    let connection_handle = ConnectionHandle {
        task,
        received_msg_successfully,
        status,
        outbound: true,
        internal_message_tx,
    };
    (connection_handle, info_rx)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use super::{Connection, message::Request};

    /// A large response must be granted substantially more time than the
    /// heartbeat timeout, so that a slow but steadily-progressing response
    /// over a congested link is not spuriously aborted (which would stall
    /// IBD).
    #[test]
    fn large_response_read_timeout_leaves_headroom() {
        let request = Request::GetBlocks {
            locator: Vec::new(),
        };
        let timeout = Connection::response_read_timeout(
            request.read_response_limit().unwrap(),
        );
        assert!(timeout > Connection::HEARTBEAT_TIMEOUT);
    }

    /// A tiny response is still bounded, but never below the base allowance
    /// covering round-trip latency.
    #[test]
    fn small_response_read_timeout_at_least_base() {
        let limit = NonZeroUsize::new(256).unwrap();
        let timeout = Connection::response_read_timeout(limit);
        assert_eq!(timeout, Connection::MIN_READ_RESPONSE_TIMEOUT);
    }
}
