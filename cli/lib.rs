use std::{path::PathBuf, time::Duration};

use anyhow::Context as _;
use clap::{Parser, Subcommand};
use http::HeaderMap;
use jsonrpsee::{core::client::ClientT, http_client::HttpClientBuilder};

use dark_scruple_app_rpc_api::{
    MAX_RESPONSE_SIZE,
    node::{PrivateRpcClient as _, RpcClient as _, get_block::RpcClient as _},
    typewit::const_marker::Bool,
};
use dark_scruple_types::{
    BlockHash, DepositAddress, Transaction, Txid, net::PeerAddress,
};
use tracing_subscriber::layer::SubscriberExt as _;

pub mod wallet;

use wallet::{NodeClient, WalletClient};

/// Parse the JSON representation of a transaction
fn parse_transaction(
    s: &str,
) -> Result<Box<Transaction>, serde_path_to_error::Error<serde_json::Error>> {
    let mut deserializer = serde_json::Deserializer::from_str(s);
    serde_path_to_error::deserialize(&mut deserializer)
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum BlockchainCommand {
    /// Get the block with specified block hash, if it exists
    GetBlock {
        block_hash: BlockHash,
        verbose: Option<bool>,
    },
    /// Get the current block count
    GetBlockcount,
    /// Get the block hash at the specified height in the active chain, if it
    /// exists
    GetBlockHash { height: u32 },
    /// Get the network and the slot that this chain belongs to
    GetInfo,
    /// Get transaction by txid
    GetTransaction { txid: Txid },
    /// Invalidate a block, potentially re-orging to a valid ancestor of the
    /// current tip.
    InvalidateBlock { block_hash: BlockHash },
    /// Get total value of the unspent notes, in grains
    SidechainWealth,
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum MempoolCommand {
    /// Get all transactions in the mempool
    List,
    /// Remove a transaction from the mempool
    Remove { txid: Txid },
    /// Verify and broadcast a transaction
    Submit {
        #[arg(value_parser = parse_transaction)]
        transaction: Box<Transaction>,
    },
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum P2pCommand {
    /// Connect to a peer
    ConnectPeer { addr: PeerAddress },
    /// Delete peer from known_peers DB.
    /// Connections to the peer are not terminated.
    ForgetPeer { addr: PeerAddress },
    /// List peers
    ListPeers,
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum PegCommand {
    /// Tell scruple miners about a confirmed deposit or proposal output, so
    /// that they sweep it
    AnnounceScrupleOutput {
        /// Tagged keys, as returned when creating the output
        #[arg(required = true)]
        fake_keys: Vec<String>,
        /// The refund key that was used to create the output, if any
        #[arg(long)]
        refund_key: Option<String>,
    },
    /// Get the scruple address to pay in order to deposit to a shielded or
    /// deposit address
    CreateDepositOutput {
        address: DepositAddress,
        /// Scruple public key that can take back a deposit that is not swept
        #[arg(long)]
        refund_key: Option<String>,
    },
    /// Get the scruple address to pay in order to propose the next bundle of
    /// withdrawals
    CreateProposalOutput {
        /// Scruple public key that gets the proposal bond back
        #[arg(long)]
        refund_key: Option<String>,
    },
    /// Convert a shielded or deposit address to the hex that
    /// `scruple drivechain deposit --dest` takes. Does not need a node.
    DepositDest { address: DepositAddress },
    /// Get the bundle of withdrawals that should be proposed to scruple next
    NextWithdrawalBundle,
    /// List withdrawals that scruple did not pay yet, oldest first
    PendingWithdrawals,
}

#[derive(Clone, Debug, Subcommand)]
pub enum RpcCommand {
    /// Blocks and confirmed transactions
    #[command(subcommand)]
    Blockchain(BlockchainCommand),
    /// Unconfirmed transactions
    #[command(subcommand)]
    Mempool(MempoolCommand),
    /// Connections to other nodes
    #[command(subcommand)]
    P2p(P2pCommand),
    /// Deposits from scruple, and withdrawals to it
    #[command(subcommand)]
    Peg(PegCommand),
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum Command {
    #[command(flatten)]
    Rpc(RpcCommand),
    /// Keys, addresses and payments
    #[command(subcommand)]
    Wallet(wallet::Command),
}

fn default_rpc_url() -> url::Url {
    url::Url::parse("http://localhost:6098").unwrap()
}

#[derive(Clone, Debug, Parser)]
#[command(author, version, about, long_about = None)]
pub struct Cli {
    /// Base URL used for requests to the RPC server.
    #[arg(default_value_t = default_rpc_url(), long)]
    pub rpc_url: url::Url,

    #[arg(long, help = "Timeout for RPC requests in seconds (default: 60)")]
    pub timeout: Option<u64>,

    #[arg(short, long, help = "Enable verbose HTTP output")]
    pub verbose: bool,

    /// Directory of the wallet, which only the wallet commands use. The
    /// wallet's keys are never sent to the node.
    #[arg(long)]
    pub wallet_dir: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Command,
}

/// Handle a command, returning CLI output
pub async fn handle_rpc_command<RpcClient>(
    rpc_client: &RpcClient,
    command: RpcCommand,
) -> anyhow::Result<String>
where
    RpcClient: ClientT + Sync,
{
    Ok(match command {
        RpcCommand::Blockchain(command) => match command {
            BlockchainCommand::GetBlock {
                block_hash,
                verbose,
            } => match verbose {
                Some(true) => {
                    let block =
                        rpc_client.get_block(block_hash, Bool::<true>).await?;
                    serde_json::to_string_pretty(&block)?
                }
                Some(false) | None => {
                    let block =
                        rpc_client.get_block(block_hash, Bool::<false>).await?;
                    serde_json::to_string_pretty(&block)?
                }
            },
            BlockchainCommand::GetBlockcount => {
                let res = rpc_client.getblockcount().await?;
                res.to_string()
            }
            BlockchainCommand::GetBlockHash { height } => {
                let res = rpc_client.get_block_hash(height).await?;
                serde_json::to_string_pretty(&res)?
            }
            BlockchainCommand::GetInfo => {
                let res = rpc_client.get_info().await?;
                serde_json::to_string_pretty(&res)?
            }
            BlockchainCommand::GetTransaction { txid } => {
                let res = rpc_client.get_transaction(txid).await?;
                serde_json::to_string_pretty(&res)?
            }
            BlockchainCommand::InvalidateBlock { block_hash } => {
                let () = rpc_client.invalidate_block(block_hash).await?;
                String::default()
            }
            BlockchainCommand::SidechainWealth => {
                let res = rpc_client.sidechain_wealth().await?;
                res.to_string()
            }
        },
        RpcCommand::Mempool(command) => match command {
            MempoolCommand::List => {
                let res = rpc_client.get_mempool().await?;
                serde_json::to_string_pretty(&res)?
            }
            MempoolCommand::Remove { txid } => {
                let () = rpc_client.remove_from_mempool(txid).await?;
                String::default()
            }
            MempoolCommand::Submit { transaction } => {
                let res = rpc_client.submit_transaction(*transaction).await?;
                res.to_string()
            }
        },
        RpcCommand::P2p(command) => match command {
            P2pCommand::ConnectPeer { addr } => {
                let () = rpc_client.connect_peer(addr).await?;
                String::default()
            }
            P2pCommand::ForgetPeer { addr } => {
                let () = rpc_client.forget_peer(addr).await?;
                String::default()
            }
            P2pCommand::ListPeers => {
                let res = rpc_client.list_peers().await?;
                serde_json::to_string_pretty(&res)?
            }
        },
        RpcCommand::Peg(command) => match command {
            PegCommand::AnnounceScrupleOutput {
                fake_keys,
                refund_key,
            } => {
                let res = rpc_client
                    .announce_scruple_output(fake_keys, refund_key)
                    .await?;
                res.to_string()
            }
            PegCommand::CreateDepositOutput {
                address,
                refund_key,
            } => {
                let res = rpc_client
                    .create_deposit_output(address, refund_key)
                    .await?;
                serde_json::to_string_pretty(&res)?
            }
            PegCommand::CreateProposalOutput { refund_key } => {
                let res = rpc_client.create_proposal_output(refund_key).await?;
                serde_json::to_string_pretty(&res)?
            }
            PegCommand::DepositDest { address } => {
                anyhow::ensure!(
                    address.shielded_address().is_some(),
                    "nobody could spend a deposit to this address"
                );
                const_hex::encode(address.0)
            }
            PegCommand::NextWithdrawalBundle => {
                let res = rpc_client.next_withdrawal_bundle().await?;
                serde_json::to_string_pretty(&res)?
            }
            PegCommand::PendingWithdrawals => {
                let res = rpc_client.pending_withdrawals().await?;
                serde_json::to_string_pretty(&res)?
            }
        },
    })
}

fn set_tracing_subscriber() -> anyhow::Result<()> {
    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .with_file(true)
        .with_line_number(true);

    let subscriber = tracing_subscriber::registry().with(stdout_layer);
    tracing::subscriber::set_global_default(subscriber)?;
    Ok(())
}

impl Cli {
    pub async fn run(self) -> anyhow::Result<String> {
        if self.verbose {
            set_tracing_subscriber()?;
        }

        const DEFAULT_TIMEOUT: u64 = 60;

        let command = match self.command {
            Command::Rpc(command) => command,
            Command::Wallet(wallet::Command::GenerateMnemonic) => {
                return Ok(wallet::generate_mnemonic());
            }
            Command::Wallet(command) => {
                let wallet_dir = self
                    .wallet_dir
                    .or_else(wallet::default_wallet_dir)
                    .context("specify the wallet directory")?;
                let runtime = tokio::runtime::Handle::current();
                return tokio::task::spawn_blocking(move || {
                    let node = NodeClient::new(&self.rpc_url, runtime)?;
                    let client = WalletClient::new(&wallet_dir, node)?;
                    wallet::handle_command(&client, command)
                })
                .await?;
            }
        };

        let request_id = uuid::Uuid::new_v4().as_simple().to_string();

        tracing::info!("request ID: {}", request_id);

        let builder = HttpClientBuilder::default()
            .request_timeout(Duration::from_secs(
                self.timeout.unwrap_or(DEFAULT_TIMEOUT),
            ))
            .max_response_size(MAX_RESPONSE_SIZE)
            .set_rpc_middleware(
                jsonrpsee::core::middleware::RpcServiceBuilder::new()
                    .rpc_logger(1024),
            )
            .set_headers(HeaderMap::from_iter([(
                http::header::HeaderName::from_static("x-request-id"),
                http::header::HeaderValue::from_str(&request_id)?,
            )]));

        let client = builder.build(self.rpc_url)?;
        handle_rpc_command(&client, command).await
    }
}
