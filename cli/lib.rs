use std::time::Duration;

use clap::{Parser, Subcommand};
use http::HeaderMap;
use jsonrpsee::{core::client::ClientT, http_client::HttpClientBuilder};

use dark_scruple_app_rpc_api::{
    node::{PrivateRpcClient as _, RpcClient as _, get_block::RpcClient as _},
    typewit::const_marker::Bool,
    wallet::RpcClient as _,
};
use dark_scruple_types::{
    BlockHash, DepositAddress, ScrupleAddress, ShieldedAddress, Transaction,
    Txid, net::PeerAddress,
};
use tracing_subscriber::layer::SubscriberExt as _;

/// Parse the JSON representation of a transaction
fn parse_transaction(
    s: &str,
) -> Result<Box<Transaction>, serde_path_to_error::Error<serde_json::Error>> {
    let mut deserializer = serde_json::Deserializer::from_str(s);
    serde_path_to_error::deserialize(&mut deserializer)
}

#[derive(Clone, Debug, Subcommand)]
#[command(arg_required_else_help(true))]
pub enum Command {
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
    /// Get balance in grains
    Balance,
    /// Connect to a peer
    ConnectPeer { addr: PeerAddress },
    /// Get the scruple address to pay in order to deposit to a deposit address
    CreateDepositOutput {
        address: DepositAddress,
        /// Scruple public key that can take back a deposit that is not swept
        #[arg(long)]
        refund_key: Option<String>,
    },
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
    /// Get the scruple address to pay in order to propose the next bundle of
    /// withdrawals
    CreateProposalOutput {
        /// Scruple public key that gets the proposal bond back
        #[arg(long)]
        refund_key: Option<String>,
    },
    /// Transfer funds to the specified address
    CreateTransfer {
        dest: ShieldedAddress,
        #[arg(long)]
        value_grains: u64,
        #[arg(long)]
        fee_grains: u64,
        /// Message that only the recipient can read
        #[arg(long)]
        memo: Option<String>,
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
    /// Delete peer from known_peers DB.
    /// Connections to the peer are not terminated.
    ForgetPeer { addr: PeerAddress },
    /// Generate a mnemonic seed phrase
    GenerateMnemonic,
    /// Get the hash of scruple's best block
    GetBestMainchainBlockHash,
    /// Get the best sidechain block hash
    GetBestSidechainBlockHash,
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
    /// Get the deposit addresses that were given out, oldest first
    GetDepositAddresses,
    /// Get a new address
    GetNewAddress,
    /// Get a new address for a single deposit from scruple
    GetNewDepositAddress,
    /// Get transaction by txid
    GetTransaction { txid: Txid },
    /// Get wallet addresses, oldest first
    GetWalletAddresses,
    /// Get the confirmed unspent notes of the wallet
    GetWalletNotes,
    /// Get the notes that unconfirmed transactions pay to the wallet
    GetWalletNotesUnconfirmed,
    /// Invalidate a block, potentially re-orging to a valid ancestor of the
    /// current tip.
    InvalidateBlock { block_hash: BlockHash },
    /// List peers
    ListPeers,
    /// Get the bundle of withdrawals that should be proposed to scruple next
    NextWithdrawalBundle,
    /// Show OpenAPI schema
    #[command(name = "openapi-schema")]
    OpenApiSchema,
    /// List withdrawals that scruple did not pay yet, oldest first
    PendingWithdrawals,
    /// Remove a tx from the mempool
    RemoveFromMempool { txid: Txid },
    /// Start or stop merge-mining
    SetMining {
        #[arg(action = clap::ArgAction::Set)]
        enabled: bool,
    },
    /// Set the wallet seed from a mnemonic seed phrase
    SetSeedFromMnemonic { mnemonic: String },
    /// Get total value of the unspent notes, in grains
    SidechainWealth,
    /// Verify and broadcast a transaction
    SubmitTransaction {
        #[arg(value_parser = parse_transaction)]
        transaction: Box<Transaction>,
    },
    /// Stop the node
    Stop,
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

    #[command(subcommand)]
    pub command: Command,
}
/// Handle a command, returning CLI output
async fn handle_command<RpcClient>(
    rpc_client: &RpcClient,
    command: Command,
) -> anyhow::Result<String>
where
    RpcClient: ClientT + Sync,
{
    Ok(match command {
        Command::AnnounceScrupleOutput {
            fake_keys,
            refund_key,
        } => {
            let res = rpc_client
                .announce_scruple_output(fake_keys, refund_key)
                .await?;
            res.to_string()
        }
        Command::Balance => {
            let res = rpc_client.balance().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::ConnectPeer { addr } => {
            let () = rpc_client.connect_peer(addr).await?;
            String::default()
        }
        Command::CreateDepositOutput {
            address,
            refund_key,
        } => {
            let res = rpc_client
                .create_deposit_output(address, refund_key)
                .await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::BumpFee { txid, fee_grains } => {
            let res = rpc_client.bump_fee(txid, fee_grains).await?;
            res.to_string()
        }
        Command::CancelTransaction { txid, fee_grains } => {
            let res = rpc_client.cancel_transaction(txid, fee_grains).await?;
            res.to_string()
        }
        Command::CreateProposalOutput { refund_key } => {
            let res = rpc_client.create_proposal_output(refund_key).await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::CreateTransfer {
            dest,
            value_grains,
            fee_grains,
            memo,
        } => {
            let res = rpc_client
                .create_transfer(dest, value_grains, fee_grains, memo)
                .await?;
            res.to_string()
        }
        Command::CreateWithdrawal {
            scruple_address,
            amount_grains,
            fee_grains,
        } => {
            let res = rpc_client
                .create_withdrawal(scruple_address, amount_grains, fee_grains)
                .await?;
            res.to_string()
        }
        Command::ForgetPeer { addr } => {
            let () = rpc_client.forget_peer(addr).await?;
            String::default()
        }
        Command::GenerateMnemonic => rpc_client.generate_mnemonic().await?,
        Command::GetBestMainchainBlockHash => {
            let res = rpc_client.get_best_mainchain_block_hash().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetBestSidechainBlockHash => {
            let res = rpc_client.get_best_sidechain_block_hash().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetBlock {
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
        Command::GetBlockcount => {
            let res = rpc_client.getblockcount().await?;
            res.to_string()
        }
        Command::GetBlockHash { height } => {
            let res = rpc_client.get_block_hash(height).await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetDepositAddresses => {
            let res = rpc_client.get_deposit_addresses().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetNewAddress => {
            let res = rpc_client.get_new_address().await?;
            res.to_string()
        }
        Command::GetNewDepositAddress => {
            let res = rpc_client.get_new_deposit_address().await?;
            res.to_string()
        }
        Command::GetTransaction { txid } => {
            let res = rpc_client.get_transaction(txid).await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetWalletAddresses => {
            let res = rpc_client.get_wallet_addresses().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetWalletNotes => {
            let res = rpc_client.get_wallet_notes().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::GetWalletNotesUnconfirmed => {
            let res = rpc_client.get_wallet_notes_unconfirmed().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::InvalidateBlock { block_hash } => {
            let () = rpc_client.invalidate_block(block_hash).await?;
            String::default()
        }
        Command::ListPeers => {
            let res = rpc_client.list_peers().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::NextWithdrawalBundle => {
            let res = rpc_client.next_withdrawal_bundle().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::OpenApiSchema => {
            use utoipa::OpenApi as _;
            let mut schema =
                dark_scruple_app_rpc_api::open_api::RpcDoc::openapi();
            schema.merge(
                dark_scruple_app_rpc_api::node::PrivateRpcDoc::openapi(),
            );
            schema.merge(dark_scruple_app_rpc_api::node::RpcDoc::openapi());
            schema.merge(dark_scruple_app_rpc_api::wallet::RpcDoc::openapi());
            schema.to_pretty_json()?
        }
        Command::PendingWithdrawals => {
            let res = rpc_client.pending_withdrawals().await?;
            serde_json::to_string_pretty(&res)?
        }
        Command::RemoveFromMempool { txid } => {
            let () = rpc_client.remove_from_mempool(txid).await?;
            String::default()
        }
        Command::SetMining { enabled } => {
            let () = rpc_client.set_mining(enabled).await?;
            String::default()
        }
        Command::SetSeedFromMnemonic { mnemonic } => {
            let () = rpc_client.set_seed_from_mnemonic(mnemonic).await?;
            String::default()
        }
        Command::SidechainWealth => {
            let res = rpc_client.sidechain_wealth().await?;
            res.to_string()
        }
        Command::SubmitTransaction { transaction } => {
            let res = rpc_client.submit_transaction(*transaction).await?;
            res.to_string()
        }
        Command::Stop => {
            let () = rpc_client.stop().await?;
            String::default()
        }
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

        let request_id = uuid::Uuid::new_v4().as_simple().to_string();

        tracing::info!("request ID: {}", request_id);

        let builder = HttpClientBuilder::default()
            .request_timeout(Duration::from_secs(
                self.timeout.unwrap_or(DEFAULT_TIMEOUT),
            ))
            .set_rpc_middleware(
                jsonrpsee::core::middleware::RpcServiceBuilder::new()
                    .rpc_logger(1024),
            )
            .set_headers(HeaderMap::from_iter([(
                http::header::HeaderName::from_static("x-request-id"),
                http::header::HeaderValue::from_str(&request_id)?,
            )]));

        let client = builder.build(self.rpc_url)?;
        let result = handle_command(&client, self.command).await?;
        Ok(result)
    }
}
