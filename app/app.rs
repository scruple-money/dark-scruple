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
    bundle,
    chain::{self, SubmitTransactionError},
    mainchain,
    miner::{self, Miner},
    node::{self, FatalErrorTx, Node},
    pool,
    types::{
        Amount, DepositAddress, PendingWithdrawal, Transaction, Txid,
        Withdrawal, wallet::ScrupleOutput,
    },
    wallet::{self, Payment, Wallet},
};
use futures::StreamExt as _;
use parking_lot::Mutex;
use serde_json::{Value, json};
use thiserror::Error;
use tokio::task::JoinHandle;

#[derive(Debug, Error)]
pub enum Error {
    #[error("blockchain error")]
    Chain(#[source] Box<chain::Error>),
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    MainChain(#[from] mainchain::Error),
    #[error("miner error")]
    Miner(#[from] Box<miner::Error>),
    #[error("node error")]
    Node(#[from] Box<node::Error>),
    #[error("unexpected response from scruple")]
    ScrupleResponse,
    #[error("Failed to submit transaction")]
    SubmitTransaction(#[from] Box<SubmitTransactionError>),
    #[error("wallet error")]
    Wallet(#[from] Box<wallet::Error>),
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

impl From<wallet::Error> for Error {
    fn from(err: wallet::Error) -> Self {
        Self::Wallet(Box::new(err))
    }
}

#[derive(Debug)]
pub struct Config {
    pub add_peers: HashSet<dark_scruple::types::net::PeerAddress>,
    pub datadir: PathBuf,
    pub main_chain: mainchain::Config,
    pub mine: bool,
    pub miner: miner::Config,
    /// Pool that mines our blocks
    pub pool: Option<pool::Config>,
    pub mnemonic_seed_phrase_path: Option<PathBuf>,
    pub net_addr: SocketAddr,
    pub network_magic_override:
        Option<dark_scruple::net::peer_message::MagicBytes>,
    pub server_names: HashSet<String>,
    pub wallet_dir: PathBuf,
}

/// Stops the miner, and the pool client, on drop
struct StopMiner(Arc<AtomicBool>);

impl Drop for StopMiner {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct App {
    pub node: Arc<Node>,
    pub wallet: Wallet,
    mining: Arc<AtomicBool>,
    pub runtime: Arc<tokio::runtime::Runtime>,
    /// Held while creating a transaction, so that concurrent transactions do
    /// not spend the same notes
    send_lock: Arc<Mutex<()>>,
    _stop_miner: Arc<StopMiner>,
    _task: Arc<JoinHandle<()>>,
}

impl App {
    /// Keep the wallet in sync with the node
    async fn task(node: Arc<Node>, wallet: Wallet) -> Result<(), Error> {
        let mut changes =
            futures::stream::select(node.watch_state(), node.watch_mempool());
        while let Some(()) = changes.next().await {
            let node = node.clone();
            let wallet = wallet.clone();
            let () =
                tokio::task::spawn_blocking(move || wallet.sync(node.chain()))
                    .await
                    .map_err(node::Error::from)??;
        }
        Ok(())
    }

    pub fn new(
        config: Config,
        fatal_error_tx: FatalErrorTx,
    ) -> Result<Self, Error> {
        // Node launches some tokio tasks for p2p networking, that is why we
        // need a tokio runtime here.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        std::fs::create_dir_all(&config.wallet_dir)?;
        let wallet = Wallet::new(&config.wallet_dir.join("wallet.mdb"))?;
        if let Some(seed_phrase_path) = &config.mnemonic_seed_phrase_path {
            let mnemonic = std::fs::read_to_string(seed_phrase_path)?;
            let () = wallet.set_seed_from_mnemonic(mnemonic.trim())?;
        }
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
                magic_bytes_override: config.network_magic_override,
                main_chain: config.main_chain,
                server_names: config.server_names,
            },
            &runtime,
            fatal_error_tx.clone(),
        )?);
        let task = runtime.spawn(node::supervise(
            "Wallet",
            Self::task(node.clone(), wallet.clone()),
            fatal_error_tx,
        ));
        drop(rt_guard);
        let mining = Arc::new(AtomicBool::new(config.mine));
        let stop_miner = Arc::new(AtomicBool::new(false));
        let miner = Miner::new(
            node.chain().clone(),
            wallet.clone(),
            config.miner,
            &config.wallet_dir.join("scruple-miner.seed"),
        )
        .map_err(Box::new)?;
        let _miner_handle: std::thread::JoinHandle<()> =
            std::thread::Builder::new()
                .name("miner".to_owned())
                .spawn({
                    let mining = mining.clone();
                    let stop_miner = stop_miner.clone();
                    move || miner.run(mining, stop_miner)
                })?;
        if let Some(pool) = config.pool {
            let () = pool::spawn(
                node.chain().clone(),
                wallet.clone(),
                pool,
                stop_miner.clone(),
            )?;
        }
        Ok(Self {
            node,
            wallet,
            mining,
            runtime: Arc::new(runtime),
            send_lock: Arc::new(Mutex::new(())),
            _stop_miner: Arc::new(StopMiner(stop_miner)),
            _task: Arc::new(task),
        })
    }

    pub fn is_mining(&self) -> bool {
        self.mining.load(Ordering::Relaxed)
    }

    pub fn set_mining(&self, enabled: bool) {
        self.mining.store(enabled, Ordering::Relaxed);
    }

    /// Set the wallet seed, and find the notes that belong to it
    pub fn set_seed_from_mnemonic(&self, mnemonic: &str) -> Result<(), Error> {
        let () = self.wallet.set_seed_from_mnemonic(mnemonic)?;
        let () = self.wallet.sync(self.node.chain())?;
        Ok(())
    }

    /// Create a transaction, and submit it. Takes a few seconds.
    pub fn send(
        &self,
        payment: Option<Payment>,
        withdrawal: Option<Withdrawal>,
        fee: Amount,
    ) -> Result<Txid, Error> {
        self.send_with(|wallet| {
            wallet.create_transaction(rand::rng(), payment, withdrawal, fee)
        })
    }

    /// Replace one of our transactions in the mempool by one that does the
    /// same, but pays a higher fee
    pub fn bump_fee(&self, txid: Txid, fee: Amount) -> Result<Txid, Error> {
        let chain = self.node.chain();
        let original = {
            let rotxn = chain.env().read_txn().map_err(chain::Error::from)?;
            chain
                .mempool()
                .try_get(&rotxn, txid)
                .map_err(chain::Error::from)?
                .ok_or(wallet::Error::NotReplaceable(txid))?
        };
        self.send_with(|wallet| wallet.bump_fee(rand::rng(), &original, fee))
    }

    /// Replace one of our transactions in the mempool by one that returns its
    /// notes to the wallet
    pub fn cancel_transaction(
        &self,
        txid: Txid,
        fee: Amount,
    ) -> Result<Txid, Error> {
        self.send_with(|wallet| {
            wallet.cancel_transaction(rand::rng(), txid, fee)
        })
    }

    fn send_with<F>(&self, create: F) -> Result<Txid, Error>
    where
        F: FnOnce(&Wallet) -> Result<Transaction, wallet::Error>,
    {
        let _guard = self.send_lock.lock();
        let () = self.wallet.sync(self.node.chain())?;
        let transaction = create(&self.wallet)?;
        let () = self
            .node
            .submit_transaction(&transaction)
            .map_err(Box::new)?;
        // Mark the notes as spent before creating another transaction
        let () = self.wallet.sync(self.node.chain())?;
        Ok(transaction.txid())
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
        let withdrawals = {
            let rotxn = chain.env().read_txn().map_err(chain::Error::from)?;
            chain
                .state()
                .get_bundle(&rotxn)
                .map_err(chain::Error::from)?
        };
        if withdrawals.is_empty() {
            return Ok(None);
        }
        let main_chain = chain.main_chain();
        let info = main_chain.drivechain_info()?;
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
