//! A block explorer over HTTP. It is read-only, so it can be public.

use std::{convert::Infallible, sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{Path, Query, State},
    http::{StatusCode, header},
    response::{
        Html, IntoResponse, Redirect, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::get,
};
use futures::{Stream, StreamExt as _};
use serde::Deserialize;
use tokio::{net::TcpListener, sync::watch};
use tokio_stream::wrappers::WatchStream;

use crate::{
    chain::Chain,
    node::Node,
    types::{BlockHash, Txid},
};

mod views;

const DATASTAR_JS: &str = include_str!("datastar.js");

/// Blocks arrive faster than this while syncing
const MIN_UPDATE_INTERVAL: Duration = Duration::from_secs(1);

struct Server {
    node: Node,
    /// The part of the front page that changes
    live: watch::Sender<Arc<str>>,
}

type Shared = State<Arc<Server>>;

enum Error {
    NotFound,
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
        let (status, message) = match self {
            Self::NotFound => (StatusCode::NOT_FOUND, "not found"),
            Self::Internal(err) => {
                tracing::error!("request failed: {err:#}");
                (StatusCode::INTERNAL_SERVER_ERROR, "internal error")
            }
        };
        (status, html(views::message(message))).into_response()
    }
}

fn html(markup: maud::Html) -> Html<String> {
    Html(markup.into_string())
}

async fn blocking<T, F>(node: Node, f: F) -> Result<T, Error>
where
    T: Send + 'static,
    F: FnOnce(&Chain) -> Result<T, Error> + Send + 'static,
{
    tokio::task::spawn_blocking(move || f(node.chain())).await?
}

async fn render_live(node: Node) -> Result<Arc<str>, Error> {
    blocking(node, |chain| Ok(views::live(chain)?.into_string().into())).await
}

/// Serve the explorer until there is an error
pub async fn run(node: Node, listener: TcpListener) -> std::io::Result<()> {
    let mut changes = futures::stream::select(
        node.watch_state().boxed(),
        node.watch_mempool().boxed(),
    )
    .ready_chunks(1024);
    let server = Arc::new(Server {
        node,
        live: watch::Sender::new("".into()),
    });
    let update = {
        let server = server.clone();
        async move {
            loop {
                match render_live(server.node.clone()).await {
                    Ok(live) => {
                        server.live.send_if_modified(|current| {
                            let is_modified = *current != live;
                            *current = live;
                            is_modified
                        });
                    }
                    Err(Error::NotFound) => (),
                    Err(Error::Internal(err)) => {
                        tracing::error!("failed to update: {err:#}")
                    }
                }
                tokio::time::sleep(MIN_UPDATE_INTERVAL).await;
                if changes.next().await.is_none() {
                    break;
                }
            }
        }
    };
    let router = Router::new()
        .route("/", get(index))
        .route("/updates", get(updates))
        .route("/blocks", get(blocks))
        .route("/block/{id}", get(block))
        .route("/tx/{txid}", get(transaction))
        .route("/search", get(search))
        .route("/datastar.js", get(datastar_js))
        .with_state(server);
    tokio::select! {
        res = axum::serve(listener, router) => res,
        () = update => Ok(()),
    }
}

async fn datastar_js() -> impl IntoResponse {
    let headers = [
        (header::CONTENT_TYPE, "text/javascript"),
        (header::CACHE_CONTROL, "max-age=86400"),
    ];
    (headers, DATASTAR_JS)
}

async fn index(State(server): Shared) -> Result<Html<String>, Error> {
    blocking(server.node.clone(), |chain| {
        Ok(html(views::index(views::live(chain)?)))
    })
    .await
}

/// Replaces the live part of the front page whenever it changes
async fn updates(
    State(server): Shared,
) -> Sse<impl Stream<Item = Result<Event, Infallible>>> {
    let updates = WatchStream::new(server.live.subscribe())
        .filter(|live| std::future::ready(!live.is_empty()))
        .map(|live| {
            Ok(Event::default()
                .event("datastar-patch-elements")
                .data(format!("elements {live}")))
        });
    Sse::new(updates).keep_alive(KeepAlive::default())
}

#[derive(Deserialize)]
struct BlocksQuery {
    from: u32,
}

async fn blocks(
    State(server): Shared,
    Query(BlocksQuery { from }): Query<BlocksQuery>,
) -> Result<Html<String>, Error> {
    blocking(server.node.clone(), move |chain| {
        Ok(html(views::blocks(chain, from)?))
    })
    .await
}

/// By height, or by hash
async fn block(
    State(server): Shared,
    Path(id): Path<String>,
) -> Result<Html<String>, Error> {
    blocking(server.node.clone(), move |chain| {
        let hash = match id.parse::<u32>() {
            Ok(height) => {
                let rotxn = chain.env().read_txn()?;
                chain.state().try_get_block_hash(&rotxn, height)?
            }
            Err(_) => id.parse::<BlockHash>().ok(),
        };
        let page = match hash {
            Some(hash) => views::block(chain, hash)?,
            None => None,
        };
        page.map(html).ok_or(Error::NotFound)
    })
    .await
}

async fn transaction(
    State(server): Shared,
    Path(txid): Path<String>,
) -> Result<Html<String>, Error> {
    let txid = txid.parse::<Txid>().map_err(|_| Error::NotFound)?;
    blocking(server.node.clone(), move |chain| {
        views::transaction(chain, txid)?
            .map(html)
            .ok_or(Error::NotFound)
    })
    .await
}

#[derive(Deserialize)]
struct SearchQuery {
    q: String,
}

async fn search(
    State(server): Shared,
    Query(SearchQuery { q }): Query<SearchQuery>,
) -> Result<Redirect, Error> {
    let q = q.trim().to_owned();
    if let Ok(height) = q.parse::<u32>() {
        return Ok(Redirect::to(&format!("/block/{height}")));
    }
    let hash = q.parse::<BlockHash>().map_err(|_| Error::NotFound)?;
    let is_block = blocking(server.node.clone(), move |chain| {
        let rotxn = chain.env().read_txn()?;
        Ok(chain.archive().try_get_header(&rotxn, hash)?.is_some())
    })
    .await?;
    let kind = if is_block { "block" } else { "tx" };
    Ok(Redirect::to(&format!("/{kind}/{hash}")))
}
