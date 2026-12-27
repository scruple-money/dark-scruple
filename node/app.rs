use std::{
    collections::HashSet,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use dark_scruple::{
    bundle, chain, mainchain,
    node::{self, FatalErrorTx, Node},
    pool,
    types::{DepositAddress, PendingWithdrawal, wallet::ScrupleOutput},
};
use serde_json::{Value, json};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("blockchain error")]
    Chain(#[source] Box<chain::Error>),
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    MainChain(#[from] mainchain::Error),
    #[error("node error")]
    Node(#[from] Box<node::Error>),
    #[error("unexpected response from scruple")]
    ScrupleResponse,
}

impl From<chain::Error> for Error {
    fn from(err: chain::Error) -> Self {
        Self::Chain(Box::new(err))
    }
}

impl From<node::Error> for Error {
    fn from(err: node::Error) -> Self {
        Self::Node(Box::new(err))
    }
}

#[derive(Debug)]
pub struct Config {
    pub add_peers: HashSet<dark_scruple::types::net::PeerAddress>,
    pub datadir: PathBuf,
    pub main_chain: mainchain::Config,
    /// Pool that mines our blocks
    pub pool: Option<pool::Config>,
    pub net_addr: SocketAddr,
    pub server_names: HashSet<String>,
}

/// Stops the pool client on drop
struct StopPool(Arc<AtomicBool>);

impl Drop for StopPool {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct App {
    pub node: Arc<Node>,
    pub runtime: Arc<tokio::runtime::Runtime>,
    _stop_pool: Arc<StopPool>,
}

impl App {
    pub fn new(
        config: Config,
        fatal_error_tx: FatalErrorTx,
    ) -> Result<Self, Error> {
        // Node launches some tokio tasks for p2p networking, that is why we
        // need a tokio runtime here.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        tracing::info!(
            "Using scruple node at {}, drivechain slot {}",
            config.main_chain.rpc_addr,
            config.main_chain.slot,
        );
        let rt_guard = runtime.enter();
        let node = Arc::new(Node::new(
            node::Config {
                add_peers: config.add_peers,
                bind_addr: config.net_addr,
                datadir: config.datadir,
                main_chain: config.main_chain.into(),
                server_names: config.server_names,
            },
            &runtime,
            fatal_error_tx,
        )?);
        drop(rt_guard);
        let stop_pool = Arc::new(AtomicBool::new(false));
        if let Some(pool) = config.pool {
            let () =
                pool::spawn(node.chain().clone(), pool, stop_pool.clone())?;
        }
        Ok(Self {
            node,
            runtime: Arc::new(runtime),
            _stop_pool: Arc::new(StopPool(stop_pool)),
        })
    }

    pub fn pending_withdrawals(&self) -> Result<Vec<PendingWithdrawal>, Error> {
        let chain = self.node.chain();
        let rotxn = chain.env().read_txn().map_err(chain::Error::from)?;
        let res = chain
            .state()
            .get_pending_withdrawals(&rotxn)
            .map_err(chain::Error::from)?;
        Ok(res)
    }

    /// The withdrawals that should be proposed to scruple. They remain the
    /// same until scruple pays them.
    pub fn next_bundle(
        &self,
    ) -> Result<Option<scruple::drivechain::Bundle>, Error> {
        let chain = self.node.chain();
        let main_chain = chain.main_chain();
        // Must come first, see `BlockBuilder::vote`
        let info = main_chain.drivechain_info()?;
        let withdrawals = chain.get_unpaid_bundle()?;
        Ok(bundle::to_approve(&withdrawals, &info, main_chain.slot()))
    }

    fn parse_output(response: Value) -> Result<ScrupleOutput, Error> {
        serde_json::from_value(response).map_err(|_| Error::ScrupleResponse)
    }

    /// The scruple output that deposits to an address
    pub fn deposit_output(
        &self,
        address: DepositAddress,
        refund_key: Option<&str>,
    ) -> Result<ScrupleOutput, Error> {
        let response = self
            .node
            .chain()
            .main_chain()
            .deposit_output(address, refund_key)?;
        Self::parse_output(response)
    }

    /// The scruple output that proposes the next bundle.
    /// `None` if there is nothing to withdraw.
    pub fn proposal_output(
        &self,
        refund_key: Option<&str>,
    ) -> Result<Option<ScrupleOutput>, Error> {
        let Some(bundle) = self.next_bundle()? else {
            return Ok(None);
        };
        let main_chain = self.node.chain().main_chain();
        let receivers: Vec<Value> = bundle
            .receivers()
            .iter()
            .map(|output| {
                let address = dark_scruple::types::ScrupleAddress {
                    version: output.addr_version,
                    hash: output.addr_hash,
                };
                json!({
                    "receiver": main_chain.format_address(&address),
                    "amount": output.amount,
                })
            })
            .collect();
        let mut params = json!({
            "slot": main_chain.slot(),
            "receivers": receivers,
        });
        if let Some(refund_key) = refund_key {
            params["refund_key"] = refund_key.into();
        }
        let response = main_chain.call("drivechain_propose", params)?;
        Self::parse_output(response).map(Some)
    }

    /// Announce a confirmed output, so that scruple miners sweep it.
    /// Returns the scruple txid of the announcement.
    pub fn announce_output(
        &self,
        fake_keys: &[String],
        refund_key: Option<&str>,
    ) -> Result<String, Error> {
        let mut request = json!({ "fake_keys": fake_keys });
        if let Some(refund_key) = refund_key {
            request["refund_key"] = refund_key.into();
        }
        let response = self
            .node
            .chain()
            .main_chain()
            .call("drivechain_announce", json!({ "requests": [request] }))?;
        let txid = response["txid"].as_str().ok_or(Error::ScrupleResponse)?;
        Ok(txid.to_owned())
    }
}
