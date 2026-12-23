use std::net::SocketAddr;

use dark_scruple::{
    chain,
    types::{
        Amount, Block, BlockHash, DepositAddress, MainBlockHash,
        PendingWithdrawal, ScrupleAddress, ShieldedAddress, Transaction, Txid,
        Withdrawal,
        net::{Peer, PeerAddress},
        wallet::{Balance, ScrupleOutput},
    },
    wallet::{self, MEMO_SIZE, Payment},
};
use dark_scruple_app_rpc_api::{self as rpc_api, typewit::const_marker::Bool};
use jsonrpsee::{
    core::{RpcResult, async_trait, middleware::RpcServiceBuilder},
    server::Server,
    types::ErrorObject,
};
use tower_http::{
    cors::CorsLayer,
    request_id::{
        MakeRequestId, PropagateRequestIdLayer, RequestId, SetRequestIdLayer,
    },
    trace::{DefaultOnFailure, DefaultOnResponse, TraceLayer},
};

use crate::app::App;

fn custom_err_msg(err_msg: impl Into<String>) -> ErrorObject<'static> {
    ErrorObject::owned(-1, err_msg.into(), Option::<()>::None)
}

fn custom_err<Error>(error: Error) -> ErrorObject<'static>
where
    anyhow::Error: From<Error>,
{
    let error = anyhow::Error::from(error);
    custom_err_msg(format!("{error:#}"))
}

/// Encode a text memo
pub fn encode_memo(memo: &str) -> anyhow::Result<[u8; MEMO_SIZE]> {
    let mut res = [0; MEMO_SIZE];
    let Some(prefix) = res.get_mut(..memo.len()) else {
        anyhow::bail!("memo is longer than {MEMO_SIZE} bytes");
    };
    prefix.copy_from_slice(memo.as_bytes());
    Ok(res)
}

/// Decode a memo, if it is text
pub fn decode_memo(memo: &[u8]) -> Option<String> {
    if memo.is_empty() {
        return None;
    }
    std::str::from_utf8(memo).ok().map(str::to_owned)
}

#[derive(Clone)]
#[repr(transparent)]
pub struct RpcServerImpl<const ENABLE_PRIVATE_API: bool> {
    app: App,
}

pub struct PrivateOnlyRpcServerImpl;

#[async_trait]
impl rpc_api::open_api::RpcServer for PrivateOnlyRpcServerImpl {
    async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi> {
        use utoipa::OpenApi as _;
        let mut res = rpc_api::open_api::RpcDoc::openapi();
        res.merge(rpc_api::node::PrivateRpcDoc::openapi());
        res.merge(rpc_api::wallet::RpcDoc::openapi());
        Ok(res)
    }
}

#[async_trait]
impl rpc_api::open_api::RpcServer for RpcServerImpl<false> {
    async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi> {
        use utoipa::OpenApi as _;
        let mut res = rpc_api::open_api::RpcDoc::openapi();
        res.merge(rpc_api::node::RpcDoc::openapi());
        Ok(res)
    }
}

#[async_trait]
impl rpc_api::open_api::RpcServer for RpcServerImpl<true> {
    async fn openapi_schema(&self) -> RpcResult<utoipa::openapi::OpenApi> {
        use utoipa::OpenApi as _;
        let mut res = rpc_api::open_api::RpcDoc::openapi();
        res.merge(rpc_api::node::PrivateRpcDoc::openapi());
        res.merge(rpc_api::node::RpcDoc::openapi());
        res.merge(rpc_api::wallet::RpcDoc::openapi());
        Ok(res)
    }
}

impl<const ENABLE_PRIVATE_API: bool> RpcServerImpl<ENABLE_PRIVATE_API> {
    /// Run a function that takes a while
    async fn blocking<T, Error, F>(&self, f: F) -> RpcResult<T>
    where
        T: Send + 'static,
        Error: Send + 'static,
        anyhow::Error: From<Error>,
        F: FnOnce(App) -> Result<T, Error> + Send + 'static,
    {
        let app = self.app.clone();
        tokio::task::spawn_blocking(move || f(app))
            .await
            .map_err(custom_err::<tokio::task::JoinError>)?
            .map_err(custom_err::<Error>)
    }

    fn try_get_block(&self, hash: BlockHash) -> RpcResult<Option<Block>> {
        let chain = self.app.node.chain();
        let rotxn = chain.env().read_txn().map_err(custom_err)?;
        chain
            .archive()
            .try_get_block(&rotxn, hash)
            .map_err(custom_err)
    }
}

#[async_trait]
impl rpc_api::node::PrivateRpcServer for RpcServerImpl<true> {
    async fn connect_peer(&self, addr: PeerAddress) -> RpcResult<()> {
        let resolved_addr = dark_scruple::net::resolve_peer_address(
            self.app.node.dns_resolver(),
            addr,
        )
        .await
        .map_err(custom_err)?;
        self.app
            .node
            .connect_peer(resolved_addr)
            .map_err(custom_err)
    }

    async fn forget_peer(&self, addr: PeerAddress) -> RpcResult<()> {
        match self.app.node.forget_peer(&addr) {
            Ok(_) => Ok(()),
            Err(err) => Err(custom_err(err)),
        }
    }

    async fn invalidate_block(&self, block_hash: BlockHash) -> RpcResult<()> {
        self.blocking(move |app| app.node.chain().invalidate_block(block_hash))
            .await
    }

    async fn remove_from_mempool(&self, txid: Txid) -> RpcResult<()> {
        self.blocking(move |app| {
            let chain = app.node.chain();
            let mut rwtxn =
                chain.env().write_txn().map_err(chain::Error::from)?;
            let _: bool = chain
                .mempool()
                .delete(&mut rwtxn, txid)
                .map_err(chain::Error::from)?;
            rwtxn.commit().map_err(chain::Error::from)
        })
        .await
    }

    async fn stop(&self) {
        std::process::exit(0);
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool>
    rpc_api::node::get_block::RpcServer<Bool<false>>
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn get_block(
        &self,
        block_hash: BlockHash,
        _verbose: Bool<false>,
    ) -> RpcResult<Option<Block>> {
        self.try_get_block(block_hash)
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool>
    rpc_api::node::get_block::RpcServer<Bool<true>>
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn get_block(
        &self,
        block_hash: BlockHash,
        _verbose: Bool<true>,
    ) -> RpcResult<Option<rpc_api::node::get_block::BlockVerbose>> {
        let Some(block) = self.try_get_block(block_hash)? else {
            return Ok(None);
        };
        let transactions = block
            .body
            .transactions
            .into_iter()
            .map(|tx| {
                Ok(rpc_api::node::TransactionVerbose {
                    canonical_bytes: borsh::to_vec(&tx)?,
                    tx,
                })
            })
            .collect::<std::io::Result<_>>()
            .map_err(custom_err)?;
        Ok(Some(rpc_api::node::get_block::BlockVerbose {
            header: block.header,
            aux_proof: block.aux_proof,
            body: rpc_api::node::get_block::BodyVerbose {
                coinbase: block.body.coinbase,
                transactions,
            },
        }))
    }
}

#[async_trait]
impl<const ENABLE_PRIVATE_API: bool> rpc_api::node::RpcServer
    for RpcServerImpl<ENABLE_PRIVATE_API>
{
    async fn get_best_mainchain_block_hash(&self) -> RpcResult<MainBlockHash> {
        self.blocking(|app| app.node.chain().main_chain().tip())
            .await
            .map(|tip| tip.main_ref.hash)
    }

    async fn get_best_sidechain_block_hash(
        &self,
    ) -> RpcResult<Option<BlockHash>> {
        self.app.node.try_get_best_hash().map_err(custom_err)
    }

    async fn get_block_hash(
        &self,
        height: u32,
    ) -> RpcResult<Option<BlockHash>> {
        let chain = self.app.node.chain();
        let rotxn = chain.env().read_txn().map_err(custom_err)?;
        chain
            .state()
            .try_get_block_hash(&rotxn, height)
            .map_err(custom_err)
    }

    async fn get_transaction(
        &self,
        txid: Txid,
    ) -> RpcResult<Option<rpc_api::node::GetTransactionResponse>> {
        let chain = self.app.node.chain();
        let rotxn = chain.env().read_txn().map_err(custom_err)?;
        if let Some((block_hash, tx_index)) = chain
            .state()
            .try_get_tx_inclusion(&rotxn, txid)
            .map_err(custom_err)?
        {
            let body = chain
                .archive()
                .get_body(&rotxn, block_hash)
                .map_err(custom_err)?;
            let tx = body
                .transactions
                .into_iter()
                .nth(tx_index as usize)
                .ok_or_else(|| custom_err_msg("missing transaction"))?;
            return Ok(Some(rpc_api::node::GetTransactionResponse {
                tx,
                block_hash: Some(block_hash),
            }));
        }
        let tx = chain.mempool().try_get(&rotxn, txid).map_err(custom_err)?;
        Ok(tx.map(|tx| rpc_api::node::GetTransactionResponse {
            tx,
            block_hash: None,
        }))
    }

    async fn getblockcount(&self) -> RpcResult<u32> {
        let height = self.app.node.try_get_height().map_err(custom_err)?;
        Ok(height.map_or(0, |height| height + 1))
    }

    async fn list_peers(&self) -> RpcResult<Vec<Peer>> {
        Ok(self.app.node.get_active_peers())
    }

    async fn next_withdrawal_bundle(
        &self,
    ) -> RpcResult<Option<rpc_api::node::WithdrawalBundle>> {
        let bundle = self.blocking(|app| app.next_bundle()).await?;
        Ok(bundle.map(|bundle| rpc_api::node::WithdrawalBundle {
            id: const_hex::encode(bundle.id()),
            total_grains: bundle.total(),
            withdrawals: bundle
                .receivers()
                .iter()
                .map(|output| Withdrawal {
                    receiver: ScrupleAddress {
                        version: output.addr_version,
                        hash: output.addr_hash,
                    },
                    payout: Amount::from_grains(output.amount),
                })
                .collect(),
        }))
    }

    async fn pending_withdrawals(&self) -> RpcResult<Vec<PendingWithdrawal>> {
        self.app.pending_withdrawals().map_err(custom_err)
    }

    async fn sidechain_wealth(&self) -> RpcResult<u64> {
        let chain = self.app.node.chain();
        let rotxn = chain.env().read_txn().map_err(custom_err)?;
        let value = chain.state().get_pool_value(&rotxn).map_err(custom_err)?;
        Ok(value.to_grains())
    }

    async fn submit_transaction(
        &self,
        transaction: Transaction,
    ) -> RpcResult<Txid> {
        self.blocking(move |app| {
            app.node
                .submit_transaction(&transaction)
                .map(|()| transaction.txid())
        })
        .await
    }
}

fn wallet_note(
    address: ShieldedAddress,
    value: Amount,
    memo: &[u8],
    height: Option<u32>,
    origin: wallet::NoteOrigin,
) -> rpc_api::wallet::WalletNote {
    use rpc_api::wallet::NoteOrigin;
    let (address, origin, txid) = match origin {
        wallet::NoteOrigin::Coinbase(_) => {
            (Some(address), NoteOrigin::Coinbase, None)
        }
        wallet::NoteOrigin::Deposit(_) => (None, NoteOrigin::Deposit, None),
        wallet::NoteOrigin::Transaction(txid) => {
            (Some(address), NoteOrigin::Transaction, Some(txid))
        }
    };
    rpc_api::wallet::WalletNote {
        address,
        height,
        memo: decode_memo(memo),
        origin,
        txid,
        value_grains: value.to_grains(),
    }
}

#[async_trait]
impl rpc_api::wallet::RpcServer for RpcServerImpl<true> {
    async fn announce_scruple_output(
        &self,
        fake_keys: Vec<String>,
        refund_key: Option<String>,
    ) -> RpcResult<String> {
        self.blocking(move |app| {
            app.announce_output(&fake_keys, refund_key.as_deref())
        })
        .await
    }

    async fn balance(&self) -> RpcResult<Balance> {
        self.app.wallet.get_balance().map_err(custom_err)
    }

    async fn bump_fee(&self, txid: Txid, fee_grains: u64) -> RpcResult<Txid> {
        self.blocking(move |app| {
            app.bump_fee(txid, Amount::from_grains(fee_grains))
        })
        .await
    }

    async fn cancel_transaction(
        &self,
        txid: Txid,
        fee_grains: u64,
    ) -> RpcResult<Txid> {
        self.blocking(move |app| {
            app.cancel_transaction(txid, Amount::from_grains(fee_grains))
        })
        .await
    }

    async fn create_deposit_output(
        &self,
        address: DepositAddress,
        refund_key: Option<String>,
    ) -> RpcResult<ScrupleOutput> {
        self.blocking(move |app| {
            app.deposit_output(address, refund_key.as_deref())
        })
        .await
    }

    async fn create_proposal_output(
        &self,
        refund_key: Option<String>,
    ) -> RpcResult<Option<ScrupleOutput>> {
        self.blocking(move |app| app.proposal_output(refund_key.as_deref()))
            .await
    }

    async fn create_transfer(
        &self,
        dest: ShieldedAddress,
        value_grains: u64,
        fee_grains: u64,
        memo: Option<String>,
    ) -> RpcResult<Txid> {
        let payment = Payment {
            address: dest,
            value: Amount::from_grains(value_grains),
            memo: encode_memo(memo.as_deref().unwrap_or_default())
                .map_err(custom_err)?,
        };
        self.blocking(move |app| {
            app.send(Some(payment), None, Amount::from_grains(fee_grains))
        })
        .await
    }

    async fn create_withdrawal(
        &self,
        scruple_address: ScrupleAddress,
        amount_grains: u64,
        fee_grains: u64,
    ) -> RpcResult<Txid> {
        let withdrawal = Withdrawal {
            receiver: scruple_address,
            payout: Amount::from_grains(amount_grains),
        };
        self.blocking(move |app| {
            app.send(None, Some(withdrawal), Amount::from_grains(fee_grains))
        })
        .await
    }

    async fn generate_mnemonic(&self) -> RpcResult<String> {
        let mnemonic = bip39::Mnemonic::new(
            bip39::MnemonicType::Words12,
            bip39::Language::English,
        );
        Ok(mnemonic.to_string())
    }

    async fn get_deposit_addresses(&self) -> RpcResult<Vec<DepositAddress>> {
        self.app.wallet.get_deposit_addresses().map_err(custom_err)
    }

    async fn get_new_address(&self) -> RpcResult<ShieldedAddress> {
        self.app.wallet.get_new_address().map_err(custom_err)
    }

    async fn get_new_deposit_address(&self) -> RpcResult<DepositAddress> {
        self.app
            .wallet
            .get_new_deposit_address()
            .map_err(custom_err)
    }

    async fn get_wallet_addresses(&self) -> RpcResult<Vec<ShieldedAddress>> {
        self.app.wallet.get_addresses().map_err(custom_err)
    }

    async fn get_wallet_notes(
        &self,
    ) -> RpcResult<Vec<rpc_api::wallet::WalletNote>> {
        let notes = self.app.wallet.get_notes().map_err(custom_err)?;
        Ok(notes
            .into_iter()
            .map(|note| {
                wallet_note(
                    note.note.recipient(),
                    note.note.value(),
                    &note.memo,
                    Some(note.height),
                    note.origin,
                )
            })
            .collect())
    }

    async fn get_wallet_notes_unconfirmed(
        &self,
    ) -> RpcResult<Vec<rpc_api::wallet::WalletNote>> {
        let notes = self
            .app
            .wallet
            .get_unconfirmed_notes()
            .map_err(custom_err)?;
        Ok(notes
            .into_iter()
            .map(|note| {
                wallet_note(
                    note.note.recipient(),
                    note.note.value(),
                    &note.memo,
                    None,
                    wallet::NoteOrigin::Transaction(note.txid),
                )
            })
            .collect())
    }

    async fn set_mining(&self, enabled: bool) -> RpcResult<()> {
        self.app.set_mining(enabled);
        Ok(())
    }

    async fn set_seed_from_mnemonic(&self, mnemonic: String) -> RpcResult<()> {
        self.blocking(move |app| app.set_seed_from_mnemonic(&mnemonic))
            .await
    }
}

#[derive(Clone, Debug)]
struct RequestIdMaker;

impl MakeRequestId for RequestIdMaker {
    fn make_request_id<B>(
        &mut self,
        _: &http::Request<B>,
    ) -> Option<RequestId> {
        use uuid::Uuid;
        // the 'simple' format renders the UUID with no dashes, which
        // makes for easier copy/pasting.
        let id = Uuid::new_v4();
        let id = id.as_simple();
        let id = format!("req_{id}"); // prefix all IDs with "req_", to make them easier to identify

        let Ok(header_value) = http::HeaderValue::from_str(&id) else {
            return None;
        };

        Some(RequestId::new(header_value))
    }
}

pub struct ServerAddesses {
    pub _rpc_addr: SocketAddr,
    pub _private_rpc_addr: SocketAddr,
}

pub async fn run_server(
    app: App,
    private_rpc_addr: SocketAddr,
    rpc_addr: SocketAddr,
) -> anyhow::Result<ServerAddesses> {
    const REQUEST_ID_HEADER: &str = "x-request-id";

    // Ordering here matters! Order here is from official docs on request IDs tracings
    // https://docs.rs/tower-http/latest/tower_http/request_id/index.html#using-trace
    let tracer = || {
        tower::ServiceBuilder::new()
            .layer(SetRequestIdLayer::new(
                http::HeaderName::from_static(REQUEST_ID_HEADER),
                RequestIdMaker,
            ))
            .layer(
                TraceLayer::new_for_http()
                    .make_span_with(move |request: &http::Request<_>| {
                        let request_id = request
                            .headers()
                            .get(http::HeaderName::from_static(
                                REQUEST_ID_HEADER,
                            ))
                            .and_then(|h| h.to_str().ok())
                            .filter(|s| !s.is_empty());

                        tracing::span!(
                            tracing::Level::DEBUG,
                            "request",
                            method = %request.method(),
                            uri = %request.uri(),
                            request_id , // this is needed for the record call below to work
                        )
                    })
                    .on_request(())
                    .on_eos(())
                    .on_response(
                        DefaultOnResponse::new().level(tracing::Level::INFO),
                    )
                    .on_failure(
                        DefaultOnFailure::new().level(tracing::Level::ERROR),
                    ),
            )
            .layer(PropagateRequestIdLayer::new(http::HeaderName::from_static(
                REQUEST_ID_HEADER,
            )))
            .into_inner()
    };

    let http_middleware = || {
        tower::ServiceBuilder::new()
            .layer(tracer())
            .layer(CorsLayer::permissive())
    };
    let rpc_middleware = || RpcServiceBuilder::new().rpc_logger(1024);

    let server = Server::builder()
        .set_http_middleware(http_middleware())
        .set_rpc_middleware(rpc_middleware())
        .build(rpc_addr)
        .await?;
    let rpc_server_addr = server.local_addr()?;

    let (_task_handle, server_addrs) = if private_rpc_addr != rpc_addr {
        let private_rpc_server = Server::builder()
            .set_http_middleware(http_middleware())
            .set_rpc_middleware(rpc_middleware())
            .build(private_rpc_addr)
            .await?;
        let private_rpc_server_addr = private_rpc_server.local_addr()?;

        let rpc_server_handle = {
            let rpc_server_impl = RpcServerImpl::<false> { app: app.clone() };
            let mut rpc_module =
                rpc_api::open_api::RpcServer::into_rpc(rpc_server_impl.clone());
            rpc_module.merge(
                rpc_api::node::get_block::untyped::RpcServer::into_rpc(
                    rpc_server_impl.clone(),
                ),
            )?;
            rpc_module
                .merge(rpc_api::node::RpcServer::into_rpc(rpc_server_impl))?;
            server.start(rpc_module)
        };
        let private_only_rpc_server_handle = {
            let rpc_server_impl = RpcServerImpl::<true> { app };
            let mut rpc_module = rpc_api::open_api::RpcServer::into_rpc(
                PrivateOnlyRpcServerImpl,
            );
            rpc_module.merge(
                rpc_api::node::get_block::untyped::RpcServer::into_rpc(
                    rpc_server_impl.clone(),
                ),
            )?;
            rpc_module.merge(rpc_api::node::PrivateRpcServer::into_rpc(
                rpc_server_impl.clone(),
            ))?;
            rpc_module
                .merge(rpc_api::wallet::RpcServer::into_rpc(rpc_server_impl))?;
            private_rpc_server.start(rpc_module)
        };
        let server_addrs = ServerAddesses {
            _rpc_addr: rpc_server_addr,
            _private_rpc_addr: private_rpc_server_addr,
        };
        let task_handle = tokio::spawn(async {
            tokio::select! {
                () = rpc_server_handle.stopped() => (),
                () = private_only_rpc_server_handle.stopped() => (),
            }
        });
        (task_handle, server_addrs)
    } else {
        let rpc_server_impl = RpcServerImpl::<true> { app };
        let mut rpc_module =
            rpc_api::open_api::RpcServer::into_rpc(rpc_server_impl.clone());
        rpc_module.merge(rpc_api::node::PrivateRpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module.merge(
            rpc_api::node::get_block::untyped::RpcServer::into_rpc(
                rpc_server_impl.clone(),
            ),
        )?;
        rpc_module.merge(rpc_api::node::RpcServer::into_rpc(
            rpc_server_impl.clone(),
        ))?;
        rpc_module
            .merge(rpc_api::wallet::RpcServer::into_rpc(rpc_server_impl))?;

        let server_addrs = ServerAddesses {
            _rpc_addr: rpc_server_addr,
            _private_rpc_addr: rpc_server_addr,
        };
        let handle = server.start(rpc_module);
        let task_handle = tokio::spawn(handle.stopped());
        (task_handle, server_addrs)
    };
    Ok(server_addrs)
}
