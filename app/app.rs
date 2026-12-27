//! A wallet, and the node that it uses, which may run in this process

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use dark_scruple::types::ScrupleAddress;
use dark_scruple_cli_lib::wallet::{NodeClient, NodeStatus, WalletClient};
use parking_lot::RwLock;
use scruple::params::Network;

const POLL_INTERVAL: Duration = Duration::from_secs(1);

type SharedStatus = RwLock<Option<Arc<NodeStatus>>>;

#[derive(Clone)]
pub struct App {
    pub client: WalletClient,
    pub runtime: Arc<tokio::runtime::Runtime>,
    status: Arc<SharedStatus>,
    _node: Option<dark_scruple_node::app::App>,
}

pub struct Config {
    pub node_url: url::Url,
    pub wallet_dir: PathBuf,
    pub mnemonic_seed_phrase_path: Option<PathBuf>,
}

/// Keep the wallet in sync with the node, until the app is dropped
fn poll(client: &WalletClient, status: &std::sync::Weak<SharedStatus>) {
    let mut synced = None;
    let mut last_err = None;
    while let Some(shared) = status.upgrade() {
        let result = client.node_status().and_then(|status| {
            let state = (
                client.wallet.has_keys()?,
                status.tip,
                status
                    .mempool
                    .iter()
                    .map(|transaction| transaction.txid())
                    .collect::<Vec<_>>(),
            );
            *shared.write() = Some(Arc::new(status));
            if synced.as_ref() != Some(&state) {
                client.sync()?;
                synced = Some(state);
            }
            Ok(())
        });
        drop(shared);
        let err = result
            .err()
            .map(|err| format!("{:#}", anyhow::Error::from(err)));
        if let Some(err) = &err
            && last_err.as_ref() != Some(err)
        {
            tracing::warn!("failed to sync the wallet: {err}");
        }
        last_err = err;
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn set_seed(client: &WalletClient, path: &Path) -> anyhow::Result<()> {
    let mnemonic = std::fs::read_to_string(path)?;
    Ok(client.wallet.set_seed_from_mnemonic(&mnemonic)?)
}

impl App {
    pub fn new(
        config: Config,
        runtime: Arc<tokio::runtime::Runtime>,
        node: Option<dark_scruple_node::app::App>,
    ) -> anyhow::Result<Self> {
        let node_client =
            NodeClient::new(&config.node_url, runtime.handle().clone())?;
        let client = WalletClient::new(&config.wallet_dir, node_client)?;
        if let Some(path) = &config.mnemonic_seed_phrase_path {
            let () = set_seed(&client, path)?;
        }
        let status = Arc::new(SharedStatus::default());
        let _poll_handle: std::thread::JoinHandle<()> =
            std::thread::Builder::new()
                .name("wallet-sync".to_owned())
                .spawn({
                    let client = client.clone();
                    let status = Arc::downgrade(&status);
                    move || poll(&client, &status)
                })?;
        Ok(Self {
            client,
            runtime,
            status,
            _node: node,
        })
    }

    /// `None` until the node responded
    pub fn status(&self) -> Option<Arc<NodeStatus>> {
        self.status.read().clone()
    }
}

/// Format an address for the network that the node is on
pub fn format_address(status: &NodeStatus, address: &ScrupleAddress) -> String {
    let network = [Network::Mainnet, Network::Testnet, Network::Devnet]
        .into_iter()
        .find(|network| network.as_str() == status.info.network);
    match network {
        Some(network) => address.format_for_network(network),
        None => address.to_string(),
    }
}
