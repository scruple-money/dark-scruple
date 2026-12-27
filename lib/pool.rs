//! Has a scruple mining pool merge-mine this chain, and vote for its
//! withdrawal bundles, using the `scruple-mm-hook-v1` protocol.
//!
//! We push the hash of the block that we want to be mined to the pool, which
//! commits to it in the coinbase of its scruple blocks. If a share of one of
//! the pool's miners meets our target, then the pool sends us the proof of
//! work, which completes our block. The fees belong to the pool, which shares them with its
//! miners.
//!
//! All that the pool learns about a block is how much it pays in fees and how
//! many deposits it credits. It does not mine blocks that have neither.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use parking_lot::Mutex;
use serde::Deserialize;
use serde_json::{Value, json};
use thiserror::Error;

use crate::{
    block_builder::{self, BlockBuilder, BlockTemplate},
    chain::{self, Chain},
    types::{AuxProof, HeaderHash, ShieldedAddress},
    util::ErrorChain,
};

const PROTOCOL: &str = "scruple-mm-hook-v1";

/// Shown by the pool
const NAME: &str = "dark-scruple";

/// How often to look for changes
const POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Push at least this often, even if nothing changed. The pool forgets work
/// that is not refreshed, after 30 seconds by default.
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);

/// Remember blocks for this long after pushing something else, as the pool's
/// miners may still work on them
const TEMPLATE_TTL: Duration = Duration::from_secs(120);

/// How long the pool should wait for a proof before it responds
const LONG_POLL_SECS: u64 = 30;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Debug, Error)]
enum Error {
    #[error("failed to build a block")]
    BlockBuilder(#[from] block_builder::Error),
    #[error("blockchain error")]
    Chain(#[from] chain::Error),
    #[error("invalid proof")]
    InvalidProof,
    #[error("unexpected response from the pool")]
    Json(#[from] std::io::Error),
    #[error("request to the pool failed")]
    Request(#[from] Box<ureq::Transport>),
    #[error("the pool rejected the request ({status}): {message}")]
    Status { status: u16, message: String },
    #[error("unknown or expired block")]
    UnknownBlock,
}

impl From<ureq::Error> for Error {
    fn from(err: ureq::Error) -> Self {
        match err {
            ureq::Error::Status(status, response) => Self::Status {
                status,
                message: response.into_string().unwrap_or_default(),
            },
            ureq::Error::Transport(err) => Self::Request(Box::new(err)),
        }
    }
}

#[derive(Clone)]
pub struct Config {
    /// Base URL of the pool
    pub url: url::Url,
    /// Token of our drivechain slot, from the operator of the pool
    pub token: String,
    /// Address of the pool, which receives the fees of its blocks
    pub address: ShieldedAddress,
}

/// Does not show the token
impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let Self {
            url,
            token: _,
            address,
        } = self;
        f.debug_struct("Config")
            .field("url", &url.as_str())
            .field("address", &address.to_string())
            .finish_non_exhaustive()
    }
}

/// Response to pushed work
#[derive(Clone, Debug, Deserialize, Eq, PartialEq)]
struct PushResponse {
    /// Whether the pool's operator lets our blocks be mined
    merge_mine: bool,
    slot: u8,
}

/// A share that met our target
#[derive(Clone, Debug, Deserialize)]
struct Proof {
    id: u64,
    /// The hash that we pushed, which is that of a header
    block_hash: String,
    aux_proof: String,
}

#[derive(Debug, Deserialize)]
struct Proofs {
    proofs: Vec<Proof>,
}

/// A block that was pushed to the pool
struct PushedBlock {
    hash: HeaderHash,
    template: Arc<BlockTemplate>,
    /// When it was last the block to mine
    last_current: Instant,
}

/// The blocks that the pool may send a proof for
#[derive(Default)]
struct PushedBlocks(Vec<PushedBlock>);

impl PushedBlocks {
    /// Add the current block, and forget old ones
    fn push(
        &mut self,
        hash: HeaderHash,
        template: BlockTemplate,
        now: Instant,
    ) {
        self.0.retain(|block| {
            block.hash != hash
                && now.saturating_duration_since(block.last_current)
                    < TEMPLATE_TTL
        });
        self.0.push(PushedBlock {
            hash,
            template: Arc::new(template),
            last_current: now,
        });
    }

    fn get(&self, hash: HeaderHash) -> Option<Arc<BlockTemplate>> {
        self.0
            .iter()
            .find(|block| block.hash == hash)
            .map(|block| block.template.clone())
    }
}

/// Logs errors, but not the same one repeatedly
#[derive(Default)]
struct ErrorLog(Option<String>);

impl ErrorLog {
    fn log(&mut self, what: &str, err: &Error) {
        let err = format!("{:#}", ErrorChain::new(err));
        if self.0.as_ref() != Some(&err) {
            tracing::warn!("{what}: {err}");
            self.0 = Some(err);
        }
    }

    fn clear(&mut self) {
        self.0 = None;
    }
}

struct Client {
    chain: Chain,
    config: Config,
    http: ureq::Agent,
    pushed: Mutex<PushedBlocks>,
    /// A proof arrived, so there is something new to mine
    refresh: AtomicBool,
    stop: Arc<AtomicBool>,
}

impl Client {
    fn is_stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn request(&self, method: &str, path: &str) -> ureq::Request {
        let url = format!(
            "{}/mm/v1/{path}",
            self.config.url.as_str().trim_end_matches('/')
        );
        self.http
            .request(method, &url)
            .timeout(REQUEST_TIMEOUT)
            .set("Authorization", &format!("Bearer {}", self.config.token))
    }

    fn get_proofs(
        &self,
        after: u64,
        wait_secs: u64,
    ) -> Result<Vec<Proof>, Error> {
        let Proofs { proofs } = self
            .request("GET", "proofs")
            .query("after", &after.to_string())
            .query("wait", &wait_secs.to_string())
            .timeout(REQUEST_TIMEOUT + Duration::from_secs(wait_secs))
            .call()?
            .into_json()?;
        Ok(proofs)
    }

    /// What the pool should mine and vote for
    fn get_work(&self, builder: &mut BlockBuilder) -> Result<Value, Error> {
        let template = builder.build()?;
        let hash = template.header.hash();
        let target_bits = template.header.bits;
        let reward = template.reward.to_grains();
        let deposits = template.deposits;
        // The proof may arrive before the response to the push
        self.pushed.lock().push(hash, template, Instant::now());
        let votes = vec![builder.vote()?];
        Ok(json!({
            "protocol": PROTOCOL,
            "chain_id": const_hex::encode(self.chain.chain_id()),
            "name": NAME,
            "block_hash": const_hex::encode(hash.0),
            "target_bits": target_bits,
            "reward": reward,
            "deposits": deposits,
            "votes": votes,
        }))
    }

    /// Push our work whenever it changes, and regularly
    fn push_work(&self, mut builder: BlockBuilder) {
        const SLEEP_INTERVAL: Duration = Duration::from_millis(100);
        let mut errors = ErrorLog::default();
        let mut last_poll: Option<Instant> = None;
        let mut last_push: Option<(Value, Instant)> = None;
        let mut last_response = None;
        while !self.is_stopped() {
            let refresh = self.refresh.swap(false, Ordering::Relaxed);
            if !refresh
                && last_poll.is_some_and(|at| at.elapsed() < POLL_INTERVAL)
            {
                std::thread::sleep(SLEEP_INTERVAL);
                continue;
            }
            last_poll = Some(Instant::now());
            let work = match self.get_work(&mut builder) {
                Ok(work) => work,
                Err(err) => {
                    errors.log("failed to create work for the pool", &err);
                    continue;
                }
            };
            if last_push.as_ref().is_some_and(|(last_work, at)| {
                *last_work == work && at.elapsed() < HEARTBEAT_INTERVAL
            }) {
                continue;
            }
            let result = self
                .request("POST", "work")
                .send_json(&work)
                .map_err(Error::from)
                .and_then(|res| Ok(res.into_json::<PushResponse>()?));
            match result {
                Ok(response) => {
                    errors.clear();
                    tracing::debug!(%work, "pushed work to the pool");
                    self.check_response(&response, &mut last_response);
                    last_push = Some((work, Instant::now()));
                }
                Err(err) => errors.log("failed to push work to the pool", &err),
            }
        }
    }

    /// Report how the pool is configured, when that changes
    fn check_response(
        &self,
        response: &PushResponse,
        last_response: &mut Option<PushResponse>,
    ) {
        if last_response.as_ref() == Some(response) {
            return;
        }
        let slot = self.chain.main_chain().slot();
        if response.slot != slot {
            tracing::error!(
                "the pool token belongs to drivechain slot {}, but this node \
                 uses slot {slot}",
                response.slot,
            );
        } else if !response.merge_mine {
            tracing::warn!("the pool only votes, but does not mine our blocks");
        } else {
            tracing::info!(url = %self.config.url, "the pool mines our blocks");
        }
        *last_response = Some(response.clone());
    }

    /// Complete the block that a proof belongs to.
    /// Returns what became of the block.
    fn accept_proof(&self, proof: &Proof) -> Result<&'static str, Error> {
        const MAX_ATTEMPTS: u32 = 5;
        let hash = const_hex::decode_to_array(&proof.block_hash)
            .map(HeaderHash)
            .map_err(|_| Error::InvalidProof)?;
        let aux_proof = const_hex::decode(&proof.aux_proof)
            .ok()
            .and_then(|bytes| {
                scruple::mergemine::AuxProof::from_bytes(&bytes).ok()
            })
            .map(AuxProof)
            .ok_or(Error::InvalidProof)?;
        let template =
            self.pushed.lock().get(hash).ok_or(Error::UnknownBlock)?;
        let block = template.as_ref().clone().into_block(aux_proof);
        let block_hash = block.hash();
        let mut attempt = 1;
        let is_new = loop {
            let err = match self.chain.store_block(&block) {
                Ok(is_new) => break is_new,
                Err(err) => err,
            };
            // Do not lose a block because our scruple node is busy, or did not
            // see the pool's latest blocks yet
            if err.is_peer_fault()
                || err.is_fatal()
                || attempt == MAX_ATTEMPTS
                || self.is_stopped()
            {
                return Err(err.into());
            }
            attempt += 1;
            std::thread::sleep(RETRY_DELAY);
        };
        if !is_new {
            return Ok("already known");
        }
        tracing::info!(
            %block_hash,
            transactions = block.body.transactions.len(),
            "the pool mined a block",
        );
        // The block is stored, so it can still be connected later
        if let Err(err) = self.chain.activate_best_chain() {
            tracing::warn!(
                "failed to connect a block from the pool: {:#}",
                ErrorChain::new(&err),
            );
        }
        let is_active = {
            let rotxn =
                self.chain.env().read_txn().map_err(chain::Error::from)?;
            self.chain
                .try_get_active_height(&rotxn, block_hash)?
                .is_some()
        };
        Ok(if is_active {
            "new tip"
        } else {
            "stored, not on the best chain"
        })
    }

    /// Wait for proofs, and publish the blocks that they complete
    fn collect_proofs(&self) {
        let mut errors = ErrorLog::default();
        // Unknown until the first response. Older proofs are for blocks that
        // we do not have any more.
        let mut last_id = None;
        while !self.is_stopped() {
            let result = match last_id {
                None => self.get_proofs(0, 0),
                Some(last_id) => self.get_proofs(last_id, LONG_POLL_SECS),
            };
            let proofs = match result {
                Ok(proofs) => proofs,
                Err(err) => {
                    errors.log("failed to get proofs from the pool", &err);
                    std::thread::sleep(RETRY_DELAY);
                    continue;
                }
            };
            errors.clear();
            let max_id = proofs.iter().map(|proof| proof.id).max();
            let is_first = last_id.is_none();
            last_id = Some(last_id.unwrap_or(0).max(max_id.unwrap_or(0)));
            if is_first {
                continue;
            }
            for proof in &proofs {
                self.handle_proof(proof);
            }
        }
    }

    fn handle_proof(&self, proof: &Proof) {
        let result = self.accept_proof(proof);
        self.refresh.store(true, Ordering::Relaxed);
        let (accepted, reason) = match result {
            Ok(reason) => (true, reason.to_owned()),
            Err(err) => {
                let reason = format!("{:#}", ErrorChain::new(&err));
                tracing::warn!(
                    block_hash = proof.block_hash,
                    "rejected a proof from the pool: {reason}",
                );
                (false, reason)
            }
        };
        // Only informs the operator of the pool
        if let Err(err) = self
            .request("POST", &format!("proofs/{}/result", proof.id))
            .send_json(json!({ "accepted": accepted, "reason": reason }))
        {
            tracing::debug!(
                "failed to report a result to the pool: {:#}",
                ErrorChain::new(&Error::from(err)),
            );
        }
    }
}

/// Use a pool until `stop` is set
pub fn spawn(
    chain: Chain,
    config: Config,
    stop: Arc<AtomicBool>,
) -> std::io::Result<()> {
    let builder = BlockBuilder::new(chain.clone(), config.address);
    let client = Arc::new(Client {
        chain,
        config,
        http: ureq::Agent::new(),
        pushed: Mutex::new(PushedBlocks::default()),
        refresh: AtomicBool::new(false),
        stop,
    });
    let _push_handle: std::thread::JoinHandle<()> = std::thread::Builder::new()
        .name("pool-work".to_owned())
        .spawn({
            let client = client.clone();
            move || client.push_work(builder)
        })?;
    let _proofs_handle: std::thread::JoinHandle<()> =
        std::thread::Builder::new()
            .name("pool-proofs".to_owned())
            .spawn(move || client.collect_proofs())?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        block_builder::MAIN_REF_CONFIRMATIONS,
        test_util::{MainEvents, TestChain},
        types::{
            Amount, Body, Deposit, DepositAddress, Header, MainRef, orchard,
        },
    };

    fn template(time: u32) -> (HeaderHash, BlockTemplate) {
        let body = Body::default();
        let header = Header {
            prev_side_hash: None,
            main_ref: MainRef {
                height: 0,
                hash: Default::default(),
            },
            time,
            bits: 0,
            merkle_root: body.compute_merkle_root(),
            orchard_root: orchard::Anchor::empty_tree(),
        };
        let template = BlockTemplate {
            header,
            body,
            reward: Amount::ZERO,
            deposits: 0,
        };
        (template.header.hash(), template)
    }

    fn address() -> ShieldedAddress {
        TestChain::new()
            .new_wallet("pool", 9)
            .get_new_address()
            .unwrap()
    }

    fn client(test: &TestChain) -> Client {
        Client {
            chain: test.chain.clone(),
            config: Config {
                url: "http://localhost:1".parse().unwrap(),
                token: "secret".to_owned(),
                address: address(),
            },
            http: ureq::Agent::new(),
            pushed: Mutex::new(PushedBlocks::default()),
            refresh: AtomicBool::new(false),
            stop: Arc::new(AtomicBool::new(false)),
        }
    }

    #[test]
    fn blocks_are_remembered_while_they_may_be_mined() {
        let start = Instant::now();
        let [(old, old_block), (new, new_block)] = [template(1), template(2)];
        let mut pushed = PushedBlocks::default();
        pushed.push(old, old_block.clone(), start);
        // Remains current for long
        let replaced = start + 2 * TEMPLATE_TTL;
        pushed.push(old, old_block, replaced);
        pushed.push(new, new_block.clone(), replaced + TEMPLATE_TTL / 2);
        assert_eq!(pushed.0.len(), 2);
        assert_eq!(pushed.get(old).unwrap().header.hash(), old);
        pushed.push(new, new_block, replaced + TEMPLATE_TTL);
        assert!(pushed.get(old).is_none());
        assert!(pushed.get(new).is_some());
    }

    #[test]
    fn token_is_not_logged() {
        let config = Config {
            url: "http://localhost:8334".parse().unwrap(),
            token: "secret".to_owned(),
            address: address(),
        };
        assert!(!format!("{config:?}").contains("secret"));
    }

    /// The pool only mines blocks that pay fees or credit deposits
    #[test]
    fn work_says_what_a_block_is_good_for() {
        let test = TestChain::new();
        let client = client(&test);
        let wallet = test.new_wallet("wallet", 1);
        let mut builder = BlockBuilder::new(test.chain.clone(), address());
        let mut work = || client.get_work(&mut builder).unwrap();
        let empty = work();
        assert_eq!(empty["reward"], 0);
        assert_eq!(empty["deposits"], 0);
        let deposit = |address| Deposit {
            address,
            value: Amount::from_grains(100_000),
        };
        let events = MainEvents {
            deposits: vec![
                deposit(wallet.get_new_deposit_address().unwrap()),
                // Not a valid address, so it is not credited
                deposit(DepositAddress([0xff; 32])),
            ],
            payouts: Vec::new(),
        };
        let slot = test.chain.main_chain().slot();
        test.scruple.add_events(slot, &events);
        // Blocks do not refer to the latest scruple blocks
        for _ in 0..MAIN_REF_CONFIRMATIONS {
            assert_eq!(work()["deposits"], 0);
            test.scruple.add_block(Vec::new());
        }
        let work = work();
        assert_eq!(work["reward"], 0);
        assert_eq!(work["deposits"], 1);
    }

    /// A pool mines a block, and sends the proof back
    #[test]
    fn proof_completes_a_block() {
        let test = TestChain::new();
        let client = client(&test);
        let mut builder = BlockBuilder::new(test.chain.clone(), address());
        let work = client.get_work(&mut builder).unwrap();
        assert_eq!(work["votes"][0]["vote"], "abstain");
        let block_hash = work["block_hash"].as_str().unwrap().to_owned();
        let hash = HeaderHash(const_hex::decode_to_array(&block_hash).unwrap());
        let header = client.pushed.lock().get(hash).unwrap().header.clone();
        let AuxProof(aux_proof) = test
            .scruple
            .prove(test.chain.chain_id(), &[header])
            .remove(0);
        let proof = Proof {
            id: 1,
            block_hash,
            aux_proof: const_hex::encode(aux_proof.to_bytes()),
        };
        assert_eq!(client.accept_proof(&proof).unwrap(), "new tip");
        assert_eq!(client.accept_proof(&proof).unwrap(), "already known");
        assert_eq!(test.tip().unwrap().0, 0);
    }
}
