//! A wallet that uses a node over RPC. The keys never leave this process.

use std::{path::Path, path::PathBuf, sync::Arc, time::Duration};

use clap::Subcommand;
use dark_scruple::{
    types::{
        Amount, BlockHash, PendingWithdrawal, ScrupleAddress, ShieldedAddress,
        Transaction, Txid, Withdrawal, light,
    },
    wallet::{self, NoteOrigin, Payment, Source, Wallet, WalletBlock},
};
use dark_scruple_app_rpc_api::{
    MAX_RESPONSE_SIZE,
    node::{NodeInfo, RpcClient as _},
};
use jsonrpsee::{
    core::client::Error as RpcError,
    http_client::{HttpClient, HttpClientBuilder},
};
use parking_lot::Mutex;
use serde::Serialize;
use thiserror::Error;
use tokio::runtime::Handle;

#[derive(Debug, Error)]
pub enum Error {
    #[error("invalid response from the node")]
    InvalidResponse,
    #[error("request to the node failed")]
    Rpc(#[from] RpcError),
    #[error("wallet error")]
    Wallet(#[from] wallet::Error),
}

/// Everything except for `client` blocks, and must not be called from async
/// code.
#[derive(Clone)]
pub struct NodeClient {
    pub client: HttpClient,
    runtime: Handle,
}

impl NodeClient {
    pub fn new(url: &url::Url, runtime: Handle) -> Result<Self, Error> {
        let client = HttpClientBuilder::default()
            .request_timeout(Duration::from_secs(60))
            .max_response_size(MAX_RESPONSE_SIZE)
            .build(url)?;
        Ok(Self { client, runtime })
    }

    /// Wait for the response to a request
    pub fn wait<T, F>(&self, request: F) -> Result<T, Error>
    where
        F: Future<Output = Result<T, RpcError>>,
    {
        Ok(self.runtime.block_on(request)?)
    }
}

impl Source for NodeClient {
    type Error = Error;

    fn block_hash(&self, height: u32) -> Result<Option<BlockHash>, Error> {
        self.wait(self.client.get_block_hash(height))
    }

    fn blocks(&self, from: u32) -> Result<Vec<WalletBlock>, Error> {
        let blocks = self.wait(self.client.get_wallet_blocks(from))?;
        const_hex::decode(blocks)
            .ok()
            .and_then(|blocks| light::decode(&blocks).ok())
            .ok_or(Error::InvalidResponse)
    }

    fn mempool(&self) -> Result<Vec<Transaction>, Error> {
        self.wait(self.client.get_mempool())
    }
}

/// What a user interface shows about the node
#[derive(Clone, Debug)]
pub struct NodeStatus {
    pub info: NodeInfo,
    pub tip: Option<(u32, BlockHash)>,
    pub mempool: Vec<Transaction>,
    pub pending_withdrawals: Vec<PendingWithdrawal>,
}

#[derive(Clone)]
pub struct WalletClient {
    pub node: NodeClient,
    pub wallet: Wallet,
    /// Held while creating a transaction, so that concurrent transactions do
    /// not spend the same notes
    send_lock: Arc<Mutex<()>>,
}

impl WalletClient {
    pub fn new(wallet_dir: &Path, node: NodeClient) -> Result<Self, Error> {
        Ok(Self {
            node,
            wallet: Wallet::new(&wallet_dir.join("wallet.mdb"))?,
            send_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn sync(&self) -> Result<(), Error> {
        Ok(self.wallet.sync(&self.node)?)
    }

    pub fn node_status(&self) -> Result<NodeStatus, Error> {
        let client = &self.node.client;
        self.node.wait(async {
            let count = client.getblockcount().await?;
            let tip = match count.checked_sub(1) {
                Some(height) => client
                    .get_block_hash(height)
                    .await?
                    .map(|hash| (height, hash)),
                None => None,
            };
            Ok(NodeStatus {
                info: client.get_info().await?,
                tip,
                mempool: client.get_mempool().await?,
                pending_withdrawals: client.pending_withdrawals().await?,
            })
        })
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
        let original = self
            .node
            .mempool()?
            .into_iter()
            .find(|transaction| transaction.txid() == txid)
            .ok_or(wallet::Error::NotReplaceable(txid))?;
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
        let () = self.sync()?;
        let transaction = create(&self.wallet)?;
        let txid = self
            .node
            .wait(self.node.client.submit_transaction(transaction))?;
        // Mark the notes as spent before creating another transaction
        if let Err(err) = self.sync() {
            tracing::warn!("sent {txid}, but failed to sync: {err:#}");
        }
        Ok(txid)
    }
}

#[derive(Clone, Debug, Subcommand)]
pub enum Command {
    /// Get balance in grains
    Balance,
    /// Replace an unconfirmed transaction of the wallet by one that does the
    /// same, but pays a higher fee
    BumpFee {
        txid: Txid,
        #[arg(long)]
        fee_grains: u64,
    },
    /// Replace an unconfirmed transaction of the wallet by one that returns
    /// the funds to the wallet
    CancelTransaction {
        txid: Txid,
        #[arg(long)]
        fee_grains: u64,
    },
    /// Transfer funds to the specified address
    CreateTransfer {
        dest: ShieldedAddress,
        #[arg(long)]
        value_grains: u64,
        #[arg(long)]
        fee_grains: u64,
    },
    /// Burn funds in order to withdraw them to a scruple address. The address
    /// and the amount are public.
    CreateWithdrawal {
        scruple_address: ScrupleAddress,
        #[arg(long)]
        amount_grains: u64,
        #[arg(long)]
        fee_grains: u64,
    },
    /// Get the deposit addresses that were given out, oldest first
    GetDepositAddresses,
    /// Get a new address
    GetNewAddress,
    /// Get a new address for a single deposit from scruple
    GetNewDepositAddress,
    /// Get wallet addresses, oldest first
    GetWalletAddresses,
    /// Get the confirmed unspent notes of the wallet
    GetWalletNotes,
    /// Get the notes that unconfirmed transactions pay to the wallet
    GetWalletNotesUnconfirmed,
    /// Set the wallet seed from 16 to 32 bytes of entropy, in hex
    SetSeedFromEntropy { entropy: String },
    /// Set the wallet seed from a mnemonic seed phrase
    SetSeedFromMnemonic { mnemonic: String },
}

/// Shielded note that belongs to the wallet
#[derive(Serialize)]
struct NoteView {
    /// `None` if the note was not paid to an address, but deposited
    address: Option<ShieldedAddress>,
    /// `None` if unconfirmed
    height: Option<u32>,
    origin: &'static str,
    txid: Option<Txid>,
    value_grains: u64,
}

impl NoteView {
    fn new(
        address: ShieldedAddress,
        value: Amount,
        height: Option<u32>,
        origin: NoteOrigin,
    ) -> Self {
        let (address, origin, txid) = match origin {
            NoteOrigin::Coinbase(_) => (Some(address), "coinbase", None),
            NoteOrigin::Deposit(_) => (None, "deposit", None),
            NoteOrigin::Transaction(txid) => {
                (Some(address), "transaction", Some(txid))
            }
        };
        Self {
            address,
            height,
            origin,
            txid,
            value_grains: value.to_grains(),
        }
    }
}

/// Handle a command, returning CLI output. Blocks.
pub fn handle_command(
    client: &WalletClient,
    command: Command,
) -> anyhow::Result<String> {
    let wallet = &client.wallet;
    Ok(match command {
        Command::Balance => {
            client.sync()?;
            serde_json::to_string_pretty(&wallet.get_balance()?)?
        }
        Command::BumpFee { txid, fee_grains } => client
            .bump_fee(txid, Amount::from_grains(fee_grains))?
            .to_string(),
        Command::CancelTransaction { txid, fee_grains } => client
            .cancel_transaction(txid, Amount::from_grains(fee_grains))?
            .to_string(),
        Command::CreateTransfer {
            dest,
            value_grains,
            fee_grains,
        } => {
            let payment = Payment {
                address: dest,
                value: Amount::from_grains(value_grains),
            };
            client
                .send(Some(payment), None, Amount::from_grains(fee_grains))?
                .to_string()
        }
        Command::CreateWithdrawal {
            scruple_address,
            amount_grains,
            fee_grains,
        } => {
            let withdrawal = Withdrawal {
                receiver: scruple_address,
                payout: Amount::from_grains(amount_grains),
            };
            client
                .send(None, Some(withdrawal), Amount::from_grains(fee_grains))?
                .to_string()
        }
        Command::GetDepositAddresses => {
            serde_json::to_string_pretty(&wallet.get_deposit_addresses()?)?
        }
        Command::GetNewAddress => wallet.get_new_address()?.to_string(),
        Command::GetNewDepositAddress => {
            wallet.get_new_deposit_address()?.to_string()
        }
        Command::GetWalletAddresses => {
            serde_json::to_string_pretty(&wallet.get_addresses()?)?
        }
        Command::GetWalletNotes => {
            client.sync()?;
            let notes: Vec<_> = wallet
                .get_notes()?
                .into_iter()
                .map(|note| {
                    NoteView::new(
                        note.note.recipient(),
                        note.note.value(),
                        Some(note.height),
                        note.origin,
                    )
                })
                .collect();
            serde_json::to_string_pretty(&notes)?
        }
        Command::GetWalletNotesUnconfirmed => {
            client.sync()?;
            let notes: Vec<_> = wallet
                .get_unconfirmed_notes()?
                .into_iter()
                .map(|note| {
                    NoteView::new(
                        note.note.recipient(),
                        note.note.value(),
                        None,
                        NoteOrigin::Transaction(note.txid),
                    )
                })
                .collect();
            serde_json::to_string_pretty(&notes)?
        }
        Command::SetSeedFromEntropy { entropy } => {
            wallet.set_seed_from_entropy(&const_hex::decode(entropy)?)?;
            String::default()
        }
        Command::SetSeedFromMnemonic { mnemonic } => {
            wallet.set_seed_from_mnemonic(&mnemonic)?;
            String::default()
        }
    })
}

/// Where the node stores its data by default, and the wallet too
pub fn default_wallet_dir() -> Option<PathBuf> {
    dirs::data_dir().map(|dir| dir.join("dark-scruple"))
}
