//! Peer connection task

use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

use futures::{StreamExt as _, channel::mpsc, stream};
use quinn::SendStream;
use tokio::{
    sync::Semaphore,
    task::{JoinSet, spawn_blocking},
    time::{Duration, MissedTickBehavior},
};

use crate::{
    chain::{self, SubmitTransactionError, Tip},
    net::peer::{
        Connection, ConnectionContext, Info, InternalMessage, MIN_PEER_VERSION,
        error::Error,
        message::{Heartbeat, MAX_LOCATOR_LEN, Request, Response},
    },
    types::{BlockHash, Transaction, VERSION},
    util::ErrorChain,
};

/// Maximum number of requests from a peer that are handled concurrently.
/// Further requests have to wait.
const MAX_CONCURRENT_REQUESTS: usize = 8;

/// Time to wait before requesting blocks again, if that did not work or did
/// not lead to new blocks
const SYNC_RETRY_DELAY: Duration = Duration::from_secs(10);

pub(in crate::net::peer) struct ConnectionTask {
    pub connection: Connection,
    pub ctxt: ConnectionContext,
    pub info_tx: mpsc::UnboundedSender<Info>,
    pub internal_message_rx: mpsc::UnboundedReceiver<InternalMessage>,
    /// `True` if a valid message has been received successfully
    pub received_msg_successfully: Arc<AtomicBool>,
}

/// Result of a task that belongs to a connection
enum TaskOutput {
    Done,
    /// `true` if another attempt can be made immediately
    Synced(bool),
}

impl ConnectionTask {
    async fn handle_get_blocks(
        connection: Connection,
        ctxt: ConnectionContext,
        response_tx: SendStream,
        locator: Vec<BlockHash>,
    ) -> Result<TaskOutput, Error> {
        if locator.len() > MAX_LOCATOR_LEN {
            return Err(Error::LocatorTooLong);
        }
        let blocks = spawn_blocking(move || {
            let rotxn = ctxt.chain.env().read_txn()?;
            ctxt.chain.get_blocks_after(&rotxn, &locator)
        })
        .await??;
        let () = connection
            .send_response(response_tx, &Response::Blocks(blocks))
            .await?;
        Ok(TaskOutput::Done)
    }

    async fn handle_push_transaction(
        connection: Connection,
        ctxt: ConnectionContext,
        info_tx: mpsc::UnboundedSender<Info>,
        response_tx: SendStream,
        transaction: Box<Transaction>,
    ) -> Result<TaskOutput, Error> {
        let (transaction, result) = spawn_blocking(move || {
            let result = ctxt.chain.submit_transaction(&transaction);
            (transaction, result)
        })
        .await?;
        let response = match result {
            Ok(is_new) => {
                if is_new {
                    // Fails only if the node is shutting down
                    let _send_err: Result<(), _> = info_tx
                        .unbounded_send(Info::NewTransaction(transaction));
                }
                Response::TransactionAccepted
            }
            Err(SubmitTransactionError::Chain(err)) => return Err(err.into()),
            // An honest peer may not have noticed yet that a transaction
            // became invalid
            Err(err) => {
                tracing::debug!(
                    addr = %connection.addr(),
                    txid = %transaction.txid(),
                    "rejected transaction: {:#}",
                    ErrorChain::new(&err),
                );
                Response::TransactionRejected
            }
        };
        let () = connection.send_response(response_tx, &response).await?;
        Ok(TaskOutput::Done)
    }

    /// Whether the peer claims to have a better tip that we do not know
    fn wants_blocks(
        ctxt: &ConnectionContext,
        peer_tip: &Tip,
    ) -> Result<bool, chain::Error> {
        let rotxn = ctxt.chain.env().read_txn()?;
        let tip = ctxt.chain.try_get_tip(&rotxn)?;
        Ok(tip.is_none_or(|tip| tip.total_work < peer_tip.total_work)
            && !ctxt.chain.archive().contains(&rotxn, peer_tip.hash)?)
    }

    /// Request blocks until the peer has no more
    async fn sync(
        connection: Connection,
        ctxt: ConnectionContext,
    ) -> Result<TaskOutput, Error> {
        // Other peers may be providing the same blocks already
        let Ok(_permit) = ctxt.sync_permits.clone().try_acquire_owned() else {
            return Ok(TaskOutput::Synced(false));
        };
        let mut synced = None;
        loop {
            let locator = {
                let chain = ctxt.chain.clone();
                spawn_blocking(move || {
                    let rotxn = chain.env().read_txn()?;
                    chain.get_block_locator(&rotxn, synced)
                })
                .await??
            };
            let Some(Response::Blocks(blocks)) = connection
                .send_request(&Request::GetBlocks { locator })
                .await?
            else {
                return Err(Error::UnexpectedResponse);
            };
            let Some(last) = blocks.last() else {
                return Ok(TaskOutput::Synced(true));
            };
            synced = Some(last.header.hash());
            let chain = ctxt.chain.clone();
            let stored = spawn_blocking(move || {
                let mut stored = false;
                for block in &blocks {
                    stored |= chain.store_block(block)?;
                    // Many blocks may refer to scruple blocks that were not
                    // read yet, which is slow. Making progress visible while
                    // doing so lets other peers sync from us.
                    if stored && block.header.height % 100 == 0 {
                        let _: bool = chain.activate_best_chain()?;
                    }
                }
                let _: bool = chain.activate_best_chain()?;
                Ok::<_, chain::Error>(stored)
            })
            .await?;
            match stored {
                Ok(true) => (),
                Ok(false) => return Ok(TaskOutput::Synced(false)),
                Err(err) if err.is_peer_fault() || err.is_fatal() => {
                    return Err(err.into());
                }
                // Our scruple node cannot answer, or not yet
                Err(err) => {
                    tracing::warn!(
                        addr = %connection.addr(),
                        "failed to process blocks, will retry: {:#}",
                        ErrorChain::new(&err),
                    );
                    return Ok(TaskOutput::Synced(false));
                }
            }
        }
    }

    async fn send_heartbeat(
        connection: Connection,
        ctxt: ConnectionContext,
    ) -> Result<TaskOutput, Error> {
        let tip = {
            let rotxn =
                ctxt.chain.env().read_txn().map_err(chain::Error::from)?;
            ctxt.chain.try_get_tip(&rotxn)?
        };
        let heartbeat = Heartbeat {
            version: *VERSION,
            tip,
        };
        let _response: Option<Response> = connection
            .send_request(&Request::Heartbeat(heartbeat))
            .await?;
        Ok(TaskOutput::Done)
    }

    async fn push_transactions(
        connection: Connection,
        transactions: Vec<Transaction>,
    ) -> Result<TaskOutput, Error> {
        for transaction in transactions {
            let request = Request::PushTransaction(Box::new(transaction));
            match connection.send_request(&request).await? {
                Some(
                    Response::TransactionAccepted
                    | Response::TransactionRejected,
                ) => (),
                Some(Response::Blocks(_)) | None => {
                    return Err(Error::UnexpectedResponse);
                }
            }
        }
        Ok(TaskOutput::Done)
    }

    pub async fn run(self) -> Result<(), Error> {
        let Self {
            connection,
            ctxt,
            info_tx,
            mut internal_message_rx,
            received_msg_successfully,
        } = self;
        // Reading a request can be interrupted at any await point, so it must
        // not be started anew each time that something else happens
        let mut requests = {
            let connection = connection.clone();
            Box::pin(stream::unfold(connection, |connection| async move {
                let request = connection.receive_request().await;
                Some((request, connection))
            }))
        };
        let mut heartbeat_interval =
            tokio::time::interval(Connection::HEARTBEAT_SEND_INTERVAL);
        heartbeat_interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // Aborted on drop
        let mut request_handlers = JoinSet::<Result<TaskOutput, Error>>::new();
        let mut tasks = JoinSet::<Result<TaskOutput, Error>>::new();
        let mut last_heartbeat = Instant::now();
        let mut syncing = false;
        let mut next_sync = Instant::now();
        let mut is_first_heartbeat = true;
        loop {
            tokio::select! {
                request = requests.next(),
                    if request_handlers.len() < MAX_CONCURRENT_REQUESTS =>
                {
                    let (request, response_tx) =
                        request.expect("the stream never ends")?;
                    received_msg_successfully
                        .store(true, std::sync::atomic::Ordering::SeqCst);
                    match request {
                        Request::Heartbeat(Heartbeat { version, tip }) => {
                            // Refuse peers whose consensus rules differ from
                            // ours, before acting on anything they send
                            if version < MIN_PEER_VERSION {
                                return Err(Error::IncompatibleVersion {
                                    version,
                                });
                            }
                            last_heartbeat = Instant::now();
                            if is_first_heartbeat {
                                is_first_heartbeat = false;
                                let transactions = {
                                    let rotxn = ctxt
                                        .chain
                                        .env()
                                        .read_txn()
                                        .map_err(chain::Error::from)?;
                                    ctxt.chain
                                        .mempool()
                                        .take_all(&rotxn)
                                        .map_err(chain::Error::from)?
                                };
                                tasks.spawn(Self::push_transactions(
                                    connection.clone(),
                                    transactions,
                                ));
                            }
                            if let Some(tip) = tip
                                && !syncing
                                && Instant::now() >= next_sync
                                && Self::wants_blocks(&ctxt, &tip)?
                            {
                                syncing = true;
                                tasks.spawn(Self::sync(
                                    connection.clone(),
                                    ctxt.clone(),
                                ));
                            }
                        }
                        Request::GetBlocks { locator } => {
                            request_handlers.spawn(Self::handle_get_blocks(
                                connection.clone(),
                                ctxt.clone(),
                                response_tx,
                                locator,
                            ));
                        }
                        Request::PushTransaction(transaction) => {
                            request_handlers.spawn(
                                Self::handle_push_transaction(
                                    connection.clone(),
                                    ctxt.clone(),
                                    info_tx.clone(),
                                    response_tx,
                                    transaction,
                                ),
                            );
                        }
                    }
                }
                Some(result) = request_handlers.join_next() => {
                    let _: TaskOutput = result??;
                }
                Some(result) = tasks.join_next() => match result?? {
                    TaskOutput::Done => (),
                    TaskOutput::Synced(success) => {
                        syncing = false;
                        if !success {
                            next_sync = Instant::now() + SYNC_RETRY_DELAY;
                        }
                    }
                },
                _ = heartbeat_interval.tick() => {
                    if last_heartbeat.elapsed()
                        > Connection::HEARTBEAT_TIMEOUT
                    {
                        return Err(Error::HeartbeatTimeout);
                    }
                    tasks.spawn(Self::send_heartbeat(
                        connection.clone(),
                        ctxt.clone(),
                    ));
                }
                Some(message) = internal_message_rx.next() => match message {
                    InternalMessage::PushTransaction(transaction) => {
                        tasks.spawn(Self::push_transactions(
                            connection.clone(),
                            vec![*transaction],
                        ));
                    }
                },
            }
        }
    }
}

/// Number of peers that can provide blocks at the same time
pub(in crate::net) fn sync_permits() -> Arc<Semaphore> {
    const MAX_CONCURRENT_SYNCS: usize = 4;
    Arc::new(Semaphore::new(MAX_CONCURRENT_SYNCS))
}
