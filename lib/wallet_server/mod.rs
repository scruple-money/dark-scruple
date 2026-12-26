//! Lets light wallets use this node, over an HTTP API that is described in
//! [`types::light`](crate::types::light).
//!
//! Everybody gets the same answers, and nothing here can reach the wallet of
//! the node, so it can be public. Whoever runs it can see who submits a
//! transaction, though. Put a proxy with TLS in front of it.

use std::{sync::Arc, time::Duration};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures::StreamExt as _;
use serde::Deserialize;
use sneed::RoTxn;
use tokio::net::TcpListener;

use crate::{
    chain::{Chain, SubmitTransactionError},
    node::Node,
    types::{
        BlockHash, Transaction,
        light::{
            self, API_VERSION, CompactAction, CompactBlock, CompactTx, Info,
            MAX_BLOCKS, Status, Tip, path,
        },
    },
    util::unix_time,
};

mod trees;

use trees::Start;

struct Server {
    node: Node,
    /// Counts changes of the tip and the mempool
    revision: tokio::sync::watch::Sender<u64>,
}

/// Serve wallets until there is an error
pub async fn run(node: Node, listener: TcpListener) -> std::io::Result<()> {
    let mut changes = futures::stream::select(
        node.watch_state().boxed(),
        node.watch_mempool().boxed(),
    );
    let server = Arc::new(Server {
        node,
        // Different after a restart, or a wallet could miss a change
        revision: tokio::sync::watch::Sender::new(unix_time() << 20),
    });
    let watch_changes = {
        let server = server.clone();
        async move {
            while changes.next().await.is_some() {
                server.revision.send_modify(|revision| *revision += 1);
            }
        }
    };
    tokio::select! {
        res = axum::serve(listener, router(server)) => res,
        () = watch_changes => Ok(()),
    }
}

/// Blocks in a response stop once there are this many bytes, more or less
const MAX_RESPONSE: usize = 8 * 1024 * 1024;

enum Error {
    /// The request is at fault
    Rejected(String),
    Internal(anyhow::Error),
}

impl<E> From<E> for Error
where
    anyhow::Error: From<E>,
{
    fn from(err: E) -> Self {
        Self::Internal(err.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        match self {
            Self::Rejected(message) => {
                (StatusCode::BAD_REQUEST, message).into_response()
            }
            Self::Internal(err) => {
                tracing::error!("request failed: {err:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error")
                    .into_response()
            }
        }
    }
}

/// Reading the database and verifying proofs block
async fn blocking<T, F>(server: Arc<Server>, f: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce(&Server) -> Result<T, Error> + Send + 'static,
{
    tokio::task::spawn_blocking(move || f(&server)).await?
}

fn router(server: Arc<Server>) -> Router {
    Router::new()
        .route(path::INFO, get(info))
        .route(path::STATUS, get(status))
        .route(path::BLOCKS, get(blocks))
        .route(path::MEMPOOL, get(mempool))
        .route(path::TREE, get(tree))
        .route(path::SUBMIT, post(submit))
        // The largest transaction that fits into a block
        .layer(DefaultBodyLimit::max(1_000_000))
        .with_state(server)
}

type Shared = State<Arc<Server>>;

async fn info(State(server): Shared) -> Json<Info> {
    let main_chain = server.node.chain().main_chain();
    Json(Info {
        api_version: API_VERSION,
        chain_id: const_hex::encode(server.node.chain().chain_id()),
        network: main_chain.network().to_string(),
        slot: main_chain.slot(),
    })
}

#[derive(Deserialize)]
struct StatusQuery {
    after: Option<u64>,
}

async fn status(
    State(server): Shared,
    Query(StatusQuery { after }): Query<StatusQuery>,
) -> Result<Json<Status>, Error> {
    if let Some(after) = after {
        let mut revision = server.revision.subscribe();
        let _changed_or_timeout = tokio::time::timeout(
            Duration::from_secs(30),
            revision.wait_for(|revision| *revision != after),
        )
        .await;
    }
    let status = blocking(server, |server| {
        // Before reading the state, so that no later change is missed
        let revision = *server.revision.borrow();
        let chain = server.node.chain();
        let rotxn = chain.env().read_txn()?;
        let tip = match chain.try_get_tip(&rotxn)? {
            Some(tip) => Some(Tip {
                height: tip.height,
                hash: tip.hash,
                time: chain.archive().get_header(&rotxn, tip.hash)?.time.into(),
            }),
            None => None,
        };
        Ok(Status { revision, tip })
    })
    .await?;
    Ok(Json(status))
}

#[derive(Deserialize)]
struct BlocksQuery {
    from: u32,
    limit: u32,
}

async fn blocks(
    State(server): Shared,
    Query(BlocksQuery { from, limit }): Query<BlocksQuery>,
) -> Result<Vec<u8>, Error> {
    blocking(server, move |server| {
        let chain = server.node.chain();
        let rotxn = chain.env().read_txn()?;
        let mut blocks = Vec::new();
        let mut size = 0;
        for height in (from..).take(limit.min(MAX_BLOCKS) as usize) {
            let hash = chain.state().try_get_block_hash(&rotxn, height)?;
            let Some(hash) = hash else {
                break;
            };
            let block = compact_block(chain, &rotxn, hash)?;
            let actions = block.coinbase.len()
                + block
                    .transactions
                    .iter()
                    .map(|tx| tx.actions.len())
                    .sum::<usize>();
            size += 200 + 32 * block.pegged.len() + 150 * actions;
            blocks.push(block);
            if size > MAX_RESPONSE {
                break;
            }
        }
        Ok(light::encode(&blocks))
    })
    .await
}

fn compact_block(
    chain: &Chain,
    rotxn: &RoTxn,
    hash: BlockHash,
) -> Result<CompactBlock, Error> {
    let header = chain.archive().get_header(rotxn, hash)?;
    let body = chain.archive().get_body(rotxn, hash)?;
    let effects = chain
        .state()
        .try_get_block_effects(rotxn, hash)?
        .unwrap_or_default();
    Ok(CompactBlock {
        height: chain.archive().get_height(rotxn, hash)?,
        hash,
        prev_hash: header.prev_side_hash,
        time: header.time.into(),
        orchard_root: header.orchard_root,
        pegged: effects
            .deposits
            .iter()
            .filter_map(|deposit| Some(deposit.note()?.cmx().0.to_bytes()))
            .collect(),
        coinbase: body
            .coinbase
            .orchard_bundle
            .as_ref()
            .map(CompactAction::from_bundle)
            .unwrap_or_default(),
        transactions: body.transactions.iter().map(CompactTx::new).collect(),
    })
}

async fn mempool(State(server): Shared) -> Result<Vec<u8>, Error> {
    blocking(server, |server| {
        let chain = server.node.chain();
        let rotxn = chain.env().read_txn()?;
        let transactions = chain.mempool().take_all(&rotxn)?;
        let transactions: Vec<_> =
            transactions.iter().map(CompactTx::new).collect();
        Ok(light::encode(&transactions))
    })
    .await
}

#[derive(Deserialize)]
struct TreeQuery {
    height: Option<u32>,
    time: Option<u64>,
}

async fn tree(
    State(server): Shared,
    Query(query): Query<TreeQuery>,
) -> Result<Vec<u8>, Error> {
    let start = match query {
        TreeQuery {
            height: Some(height),
            time: None,
        } => Start::Height(height),
        TreeQuery {
            height: None,
            time: Some(time),
        } => Start::Time(time),
        _ => {
            return Err(Error::Rejected(
                "specify either a height or a time".to_owned(),
            ));
        }
    };
    blocking(server, move |server| {
        let chain = server.node.chain();
        let rotxn = chain.env().read_txn()?;
        Ok(light::encode(&trees::get(chain, &rotxn, start)?))
    })
    .await
}

async fn submit(State(server): Shared, body: Bytes) -> Result<(), Error> {
    blocking(server, move |server| {
        let transaction: Transaction = light::decode(&body)
            .map_err(|_| Error::Rejected("invalid encoding".to_owned()))?;
        match server.node.submit_transaction(&transaction) {
            Ok(()) => Ok(()),
            Err(SubmitTransactionError::Chain(err)) => Err(err.into()),
            Err(
                err @ (SubmitTransactionError::Rejected(_)
                | SubmitTransactionError::Invalid(_)),
            ) => {
                let err = anyhow::Error::from(err);
                Err(Error::Rejected(format!("{err:#}")))
            }
        }
    })
    .await
}
