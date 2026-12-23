//! A node keeps its chain in sync with peers and with scruple.

use std::{
    collections::HashSet, net::SocketAddr, path::PathBuf, sync::Arc,
    time::Duration,
};

use futures::Stream;
use heed::EnvFlags;
use sneed::Env;

use crate::{
    chain::{self, Chain, SubmitTransactionError},
    mainchain::{self, MainChain},
    net::{DialKnownPeersHandle, Net},
    types::{
        BlockHash, MainRef, Transaction,
        net::{Peer, PeerAddress, ResolvedPeerAddress},
    },
    util::{ErrorChain, Watchable},
};

pub mod error;
pub use error::Error;
mod net_task;

#[derive(Debug)]
pub struct Config {
    pub datadir: PathBuf,
    pub bind_addr: SocketAddr,
    pub magic_bytes_override: Option<crate::net::peer_message::MagicBytes>,
    pub main_chain: mainchain::Config,
    pub add_peers: HashSet<PeerAddress>,
    pub server_names: HashSet<String>,
}

/// A long-running task that stopped with an error
#[derive(Debug, thiserror::Error)]
#[error("{task} task error: {err}")]
pub struct TaskError {
    pub task: &'static str,
    /// Rendered error chain
    pub err: String,
}

impl TaskError {
    pub fn new<E>(task: &'static str, err: &E) -> Self
    where
        E: std::error::Error,
    {
        Self {
            task,
            err: format!("{:#}", crate::util::ErrorChain::new(err)),
        }
    }
}

/// Receives the error of any task that stops. The node makes no progress once
/// its net or scruple task has ended, while its RPC server keeps answering,
/// so the owner of the process should exit on the first one.
pub type FatalErrorTx = futures::channel::mpsc::UnboundedSender<TaskError>;

/// Wrap a task that must run for the life of the node, reporting on
/// `fatal_error_tx` however it ends: an error, a panic, or returning at all.
/// A panic unwinds only the task, and a return leaves nothing running in its
/// place, so both would otherwise leave the node up with a frozen tip.
/// Aborting the spawned task, as dropping the node does, reports nothing.
pub fn supervise<Fut, E>(
    task: &'static str,
    fut: Fut,
    fatal_error_tx: FatalErrorTx,
) -> impl Future<Output = ()> + Send + 'static
where
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: std::error::Error,
{
    use futures::FutureExt as _;
    async move {
        let err = match std::panic::AssertUnwindSafe(fut).catch_unwind().await {
            Ok(Ok(())) => TaskError {
                task,
                err: "exited unexpectedly".to_owned(),
            },
            Ok(Err(err)) => TaskError::new(task, &err),
            Err(panic) => {
                let msg = panic
                    .downcast_ref::<&str>()
                    .map(|msg| (*msg).to_owned())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "non-string payload".to_owned());
                TaskError {
                    task,
                    err: format!("panicked: {msg}"),
                }
            }
        };
        tracing::error!("{err}");
        let _send_err: Result<(), _> = fatal_error_tx.unbounded_send(err);
    }
}

/// Aborts the task on drop
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort()
    }
}

/// Handles for spawned tasks / task sets
#[derive(Clone)]
struct TaskHandles {
    _dial_known_peers: Arc<DialKnownPeersHandle>,
    _main_chain: Arc<AbortOnDrop>,
    _net: Arc<AbortOnDrop>,
}

/// Follow scruple's tip. Blocks may have to be disconnected, or can only be
/// connected, once it changes.
async fn main_chain_task(chain: Chain) -> Result<(), Error> {
    const POLL_INTERVAL: Duration = Duration::from_secs(2);
    let mut last_tip: Option<MainRef> = None;
    let mut last_err: Option<String> = None;
    loop {
        let result = {
            let chain = chain.clone();
            tokio::task::spawn_blocking(move || {
                let tip = chain.main_chain().tip()?.main_ref;
                if last_tip != Some(tip) {
                    let _: bool = chain.activate_best_chain()?;
                }
                Ok::<_, chain::Error>(tip)
            })
            .await?
        };
        match result {
            Ok(tip) => {
                if last_err.take().is_some() {
                    tracing::info!("scruple node is available again");
                }
                last_tip = Some(tip);
            }
            Err(err) if err.is_fatal() => return Err(err.into()),
            Err(err) => {
                // Do not repeat the same error every few seconds
                let err = format!("{:#}", ErrorChain::new(&err));
                if last_err.as_ref() != Some(&err) {
                    tracing::warn!("failed to follow scruple: {err}");
                    last_err = Some(err);
                }
            }
        }
        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

#[derive(Clone)]
pub struct Node {
    chain: Chain,
    net: Net,
    _task_handles: TaskHandles,
}

impl Node {
    pub fn new(
        config: Config,
        runtime: &tokio::runtime::Runtime,
        fatal_error_tx: FatalErrorTx,
    ) -> Result<Self, Error> {
        let Config {
            datadir,
            bind_addr,
            magic_bytes_override,
            main_chain,
            add_peers,
            server_names,
        } = config;
        let env_path = datadir.join("data.mdb");
        std::fs::create_dir_all(&env_path)?;
        let env = {
            let mut env_open_opts =
                heed::EnvOpenOptions::new().read_txn_without_tls();
            env_open_opts
                .map_size(128 * 1024 * 1024 * 1024) // 128 GB
                .max_dbs(Chain::NUM_DBS + Net::NUM_DBS);
            // Apply LMDB "fast" flags consistent with our benchmark setup:
            // - WRITE_MAP lets us write directly into the memory map instead of
            //   copying into LMDB's page buffer, reducing syscall overhead for
            //   write-heavy workloads.
            // - MAP_ASYNC hands dirty-page flushing to the kernel so commits do
            //   not block waiting for msync, keeping latencies tight.
            // - NO_SYNC and NO_META_SYNC skip fsync calls for data and
            //   metadata; this trades durability for throughput, which is
            //   acceptable here because the state can be reconstructed from the
            //   canonical chain if a crash occurs.
            // - NO_READ_AHEAD disables kernel readahead that would otherwise
            //   touch cold pages we immediately overwrite, improving random
            //   access behaviour on SSDs used in testing.
            // - NO_TLS stops LMDB from relying on thread-local storage for
            //   reader slots so transactions can be moved across Tokio tasks.
            let fast_flags = EnvFlags::WRITE_MAP
                | EnvFlags::MAP_ASYNC
                | EnvFlags::NO_SYNC
                | EnvFlags::NO_META_SYNC
                | EnvFlags::NO_READ_AHEAD;
            unsafe { env_open_opts.flags(fast_flags) };
            unsafe { Env::open(&env_open_opts, &env_path) }?
        };
        let chain = Chain::new(env, MainChain::new(main_chain))?;
        let (net, peer_info_rx, dial_known_peers_handle) = Net::new(
            runtime.handle(),
            chain.clone(),
            magic_bytes_override,
            bind_addr,
            add_peers,
            server_names,
        )?;
        let net_task = runtime.spawn(supervise(
            "Net",
            net_task::run(net.clone(), peer_info_rx),
            fatal_error_tx.clone(),
        ));
        let main_chain_task = runtime.spawn(supervise(
            "Scruple",
            main_chain_task(chain.clone()),
            fatal_error_tx,
        ));
        Ok(Self {
            chain,
            net,
            _task_handles: TaskHandles {
                _dial_known_peers: Arc::new(dial_known_peers_handle),
                _main_chain: Arc::new(AbortOnDrop(main_chain_task)),
                _net: Arc::new(AbortOnDrop(net_task)),
            },
        })
    }

    pub fn chain(&self) -> &Chain {
        &self.chain
    }

    pub fn dns_resolver(&self) -> &Arc<hickory_resolver::TokioResolver> {
        &self.net.dns_resolver
    }

    pub fn try_get_height(&self) -> Result<Option<u32>, Error> {
        Ok(self.try_get_tip()?.map(|tip| tip.height))
    }

    pub fn try_get_best_hash(&self) -> Result<Option<BlockHash>, Error> {
        Ok(self.try_get_tip()?.map(|tip| tip.hash))
    }

    pub fn try_get_tip(&self) -> Result<Option<chain::Tip>, Error> {
        let rotxn = self.chain.env().read_txn()?;
        Ok(self.chain.try_get_tip(&rotxn)?)
    }

    /// Validate a transaction, add it to the mempool, and send it to peers
    pub fn submit_transaction(
        &self,
        transaction: &Transaction,
    ) -> Result<(), SubmitTransactionError> {
        let _: bool = self.chain.submit_transaction(transaction)?;
        // Peers may not have received it the first time, so send it even if it
        // was in the mempool already
        self.net.push_tx(HashSet::new(), transaction);
        Ok(())
    }

    pub fn connect_peer(&self, addr: ResolvedPeerAddress) -> Result<(), Error> {
        let peer_addr = addr.as_peer_address().to_owned();
        let () = self.net.connect_peer(addr).map_err(|source| {
            crate::net::Error::ConnectPeer { peer_addr, source }
        })?;
        Ok(())
    }

    pub fn forget_peer(&self, addr: &PeerAddress) -> Result<bool, Error> {
        let mut rwtxn = self.chain.env().write_txn()?;
        let res = self.net.forget_peer(&mut rwtxn, addr)?;
        rwtxn.commit()?;
        Ok(res)
    }

    pub fn get_active_peers(&self) -> Vec<Peer> {
        self.net.get_active_peers()
    }

    /// Get a notification whenever the tip changes
    pub fn watch_state(&self) -> impl Stream<Item = ()> + use<> {
        self.chain.state().watch()
    }

    /// Get a notification whenever the mempool changes
    pub fn watch_mempool(&self) -> impl Stream<Item = ()> + use<> {
        self.chain.mempool().watch()
    }
}
