//! Merge-mines this chain with scruple.
//!
//! Every hash counts for both chains: the scruple block's coinbase commits to
//! our block, so a hash that meets our target proves work for our block, and
//! a hash that meets scruple's target is a scruple block.

use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use scruple::{
    crypto::generate_keypair_from_seed,
    mergemine::{self, aux_leaf, aux_root, commitment_address},
    params::DUST_FLOOR,
    pow::{PowError, RandomXEngine, hash_meets_target},
    types::Block as ScrupleBlock,
};
use serde_json::json;
use thiserror::Error;

use crate::{
    block_builder::{self, BlockBuilder, BlockTemplate},
    chain::{self, Chain},
    mainchain,
    types::{AuxProof, Hash, ScrupleAddress},
    util::ErrorChain,
    wallet::Wallet,
};

/// Time to work on a block before including new transactions
const ROUND_DURATION: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum Error {
    #[error("failed to build a block")]
    BlockBuilder(#[from] block_builder::Error),
    #[error("blockchain error")]
    Chain(#[from] chain::Error),
    #[error("io error")]
    Io(#[from] std::io::Error),
    #[error("scruple miner key error: {0}")]
    Key(String),
    #[error(transparent)]
    MainChain(#[from] mainchain::Error),
    #[error("proof of work error: {0}")]
    Pow(PowError),
    #[error("invalid block template from scruple")]
    Template,
}

impl From<PowError> for Error {
    fn from(err: PowError) -> Self {
        Self::Pow(err)
    }
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Limits the hash rate
    pub hashes_per_sec: Option<u64>,
    /// Scruple address that is paid most of the scruple block reward.
    /// Otherwise, the whole reward is paid to the miner's own key.
    pub scruple_payout: Option<ScrupleAddress>,
    /// Vote on withdrawal bundles
    pub vote: bool,
}

/// Work for a single round
struct Work {
    scruple_block: ScrupleBlock,
    scruple_height: u64,
    seed: Hash,
    template: BlockTemplate,
    leaves: Vec<Hash>,
}

pub struct Miner {
    builder: BlockBuilder,
    chain: Chain,
    config: Config,
    engine: RandomXEngine,
    miner_pk: [u8; 83],
}

/// Read the seed of the key that receives scruple block rewards, or create it
fn read_or_create_key_seed(path: &Path) -> Result<Hash, Error> {
    match std::fs::read_to_string(path) {
        Ok(seed) => const_hex::decode_to_array(seed.trim())
            .map_err(|err| Error::Key(err.to_string())),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            use std::io::Write as _;
            let seed: Hash = rand::random();
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                options.mode(0o600);
            }
            let mut file = options.open(path)?;
            file.write_all(const_hex::encode(seed).as_bytes())?;
            file.sync_all()?;
            Ok(seed)
        }
        Err(err) => Err(err.into()),
    }
}

impl Miner {
    pub fn new(
        chain: Chain,
        wallet: Wallet,
        config: Config,
        key_seed_path: &Path,
    ) -> Result<Self, Error> {
        let seed = read_or_create_key_seed(key_seed_path)?;
        let (miner_pk, _) = generate_keypair_from_seed(seed);
        Ok(Self {
            builder: BlockBuilder::new(chain.clone(), wallet),
            chain,
            config,
            engine: RandomXEngine::new(),
            miner_pk,
        })
    }

    fn get_work(&mut self) -> Result<Work, Error> {
        let template = self.builder.build()?;
        let header_hash = template.header.hash();
        let leaves = vec![aux_leaf(self.chain.chain_id(), &header_hash.0)];
        let votes = if self.config.vote {
            vec![self.builder.vote()?]
        } else {
            Vec::new()
        };
        let main_chain = self.chain.main_chain();
        let root = aux_root(&leaves);
        let (address, amount) = match &self.config.scruple_payout {
            Some(address) => {
                (main_chain.format_address(address), Some(DUST_FLOOR))
            }
            None => {
                let commitment = ScrupleAddress {
                    version: 2,
                    hash: commitment_address(&self.miner_pk, &root),
                };
                (main_chain.format_address(&commitment), None)
            }
        };
        let scruple_template = main_chain.call(
            "get_block_template",
            json!({
                "address": address,
                "votes": votes,
                "merge_mine": {
                    "miner_pk": const_hex::encode(self.miner_pk),
                    "aux_root": const_hex::encode(root),
                    "amount": amount,
                },
            }),
        )?;
        let parse_template = || {
            let block = scruple_template["block_hex"].as_str()?;
            let block = const_hex::decode(block).ok()?;
            Some((
                ScrupleBlock::from_bytes(&block).ok()?,
                scruple_template["height"].as_u64()?,
                const_hex::decode_to_array(
                    scruple_template["seed_hash"].as_str()?,
                )
                .ok()?,
            ))
        };
        let (scruple_block, scruple_height, seed) =
            parse_template().ok_or(Error::Template)?;
        Ok(Work {
            scruple_block,
            scruple_height,
            seed,
            template,
            leaves,
        })
    }

    fn submit_block(&self, work: Work) -> Result<(), Error> {
        let aux_proof = mergemine::AuxProof::build(
            &work.scruple_block,
            work.scruple_height,
            self.miner_pk,
            &work.leaves,
            0,
        );
        let block = work.template.into_block(AuxProof(aux_proof));
        tracing::info!(
            block_hash = %block.hash(),
            height = block.header.height,
            transactions = block.body.transactions.len(),
            "mined block",
        );
        let _: bool = self.chain.store_block(&block)?;
        let _: bool = self.chain.activate_best_chain()?;
        Ok(())
    }

    /// Work on a block until it is mined, a block is mined by someone else, or
    /// there may be new transactions
    fn mine_round(&mut self, enabled: &AtomicBool) -> Result<(), Error> {
        let mut work = self.get_work()?;
        let start = Instant::now();
        let mut state_watch = self.chain.state().tip_watch();
        state_watch.mark_unchanged();
        let pause = self
            .config
            .hashes_per_sec
            .map(|rate| Duration::from_micros(1_000_000 / rate.max(1)));
        while start.elapsed() < ROUND_DURATION
            && enabled.load(Ordering::Relaxed)
            && !state_watch.has_changed().unwrap_or(true)
        {
            if let Some(pause) = pause {
                std::thread::sleep(pause);
            }
            let header = &mut work.scruple_block.header;
            header.nonce = header.nonce.wrapping_add(1);
            let pow_hash = self.engine.hash_header(work.seed, header)?;
            let is_scruple_block =
                hash_meets_target(&pow_hash, header.target_bits)?;
            let is_block =
                hash_meets_target(&pow_hash, work.template.header.bits)?;
            if is_scruple_block {
                let block = const_hex::encode(work.scruple_block.to_bytes());
                let res = self
                    .chain
                    .main_chain()
                    .call("submit_block", json!({ "block_hex": block }));
                match res {
                    Ok(_) => tracing::info!(
                        height = work.scruple_height,
                        "mined scruple block",
                    ),
                    // Our own block is still valid
                    Err(err) => tracing::warn!("{:#}", ErrorChain::new(&err)),
                }
            }
            if is_block {
                return self.submit_block(work);
            }
            if is_scruple_block {
                return Ok(());
            }
        }
        Ok(())
    }

    /// Mine while `enabled` is set, until `stop` is set
    pub fn run(mut self, enabled: Arc<AtomicBool>, stop: Arc<AtomicBool>) {
        const IDLE_INTERVAL: Duration = Duration::from_millis(200);
        const RETRY_DELAY: Duration = Duration::from_secs(1);
        let mut last_err = None;
        while !stop.load(Ordering::Relaxed) {
            if !enabled.load(Ordering::Relaxed) {
                std::thread::sleep(IDLE_INTERVAL);
                continue;
            }
            match self.mine_round(&enabled) {
                Ok(()) => last_err = None,
                Err(err) => {
                    // Do not repeat the same error every second
                    let err = format!("{:#}", ErrorChain::new(&err));
                    if last_err.as_ref() != Some(&err) {
                        tracing::warn!("failed to mine: {err}");
                        last_err = Some(err);
                    }
                    std::thread::sleep(RETRY_DELAY);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::TestChain;

    /// The same work counts for both chains, whoever is paid by scruple
    #[test]
    fn mines_both_chains() {
        const TIMEOUT: Duration = Duration::from_secs(120);
        let payout = ScrupleAddress {
            version: 1,
            hash: [5; 32],
        };
        for scruple_payout in [None, Some(payout)] {
            let test = TestChain::new();
            let dir = temp_dir::TempDir::new().unwrap();
            let config = Config {
                hashes_per_sec: None,
                scruple_payout,
                vote: true,
            };
            let mut miner = Miner::new(
                test.chain.clone(),
                test.new_wallet("miner", 1),
                config,
                &dir.child("key"),
            )
            .unwrap();
            let main_chain = test.chain.main_chain();
            let start = Instant::now();
            while test.tip().is_none()
                || main_chain.tip().unwrap().main_ref.height == 0
            {
                assert!(start.elapsed() < TIMEOUT);
                miner.mine_round(&AtomicBool::new(true)).unwrap();
            }
        }
    }
}
