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
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use scruple::{
    crypto::{format_address_bech32m, generate_keypair_from_seed},
    mergemine::{self, aux_leaf, aux_root, commitment_address},
    params::{DUST_FLOOR, MAX_FUTURE_BLOCK_TIME, NetworkParams},
    pow::{PowError, RandomXEngine, hash_meets_target},
    types::Block as ScrupleBlock,
};
use serde_json::{Value, json};
use thiserror::Error;

use crate::{
    bundle,
    chain::{self, Candidate, Chain},
    mainchain,
    types::{
        Amount, AuxProof, Block, BlockHash, Body, Coinbase, Hash, Network,
        ScrupleAddress, orchard,
    },
    util::ErrorChain,
    wallet::{self, Wallet},
};

/// Number of scruple blocks that must follow the scruple block that we refer
/// to, so that short scruple reorgs do not disconnect our blocks
const MAIN_REF_CONFIRMATIONS: u64 = 2;

/// Time to work on a block before including new transactions
const ROUND_DURATION: Duration = Duration::from_secs(3);

#[derive(Debug, Error)]
pub enum Error {
    #[error("blockchain error")]
    Chain(#[from] chain::Error),
    #[error("failed to create coinbase")]
    CoinbaseBuild(#[from] orchard::BuildError),
    #[error("failed to create coinbase output")]
    CoinbaseOutput(#[from] orchard::OutputError),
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
    #[error("wallet error")]
    Wallet(#[from] wallet::Error),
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

/// Creating a coinbase takes a while, so it is reused as long as possible
struct CachedCoinbase {
    prev_side_hash: Option<BlockHash>,
    fees: Amount,
    coinbase: Coinbase,
}

/// Work for a single round
struct Work {
    scruple_block: ScrupleBlock,
    scruple_height: u64,
    seed: Hash,
    /// Block that is complete except for its proof of work
    header: crate::types::Header,
    body: Body,
    leaves: Vec<Hash>,
}

pub struct Miner {
    chain: Chain,
    config: Config,
    engine: RandomXEngine,
    coinbase: Option<CachedCoinbase>,
    miner_pk: [u8; 83],
    wallet: Wallet,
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
            chain,
            config,
            engine: RandomXEngine::new(),
            coinbase: None,
            miner_pk,
            wallet,
        })
    }

    /// Pays the fees to a shielded output of the wallet
    fn get_coinbase(
        &mut self,
        candidate: &Candidate,
    ) -> Result<Coinbase, Error> {
        let Candidate {
            height,
            prev_side_hash,
            fees,
            ..
        } = *candidate;
        if fees == Amount::ZERO {
            return Ok(Coinbase::default());
        }
        if let Some(cached) = &self.coinbase
            && cached.prev_side_hash == prev_side_hash
            && cached.fees == fees
        {
            return Ok(cached.coinbase.clone());
        }
        let mut rng = rand::rng();
        let mut builder = orchard::Builder::new_coinbase()?;
        builder.add_output(
            None,
            self.wallet.get_internal_address()?,
            orchard::NoteValue::from_raw(fees.to_grains()),
            [0; wallet::MEMO_SIZE],
        )?;
        let (bundle, _metadata) = builder
            .build(&mut rng, None)?
            .expect("the bundle has an output");
        let bundle = bundle.create_proof(&mut rng)?;
        let sighash = Coinbase::sighash(height, prev_side_hash, &bundle);
        let coinbase = Coinbase {
            orchard_bundle: Some(bundle.apply_signatures(
                &mut rng,
                sighash,
                &[],
            )?),
        };
        self.coinbase = Some(CachedCoinbase {
            prev_side_hash,
            fees,
            coinbase: coinbase.clone(),
        });
        Ok(coinbase)
    }

    fn get_votes(&self) -> Result<Vec<Value>, Error> {
        if !self.config.vote {
            return Ok(Vec::new());
        }
        let main_chain = self.chain.main_chain();
        let info = main_chain.drivechain_info()?;
        let pending = {
            let rotxn =
                self.chain.env().read_txn().map_err(chain::Error::from)?;
            self.chain
                .state()
                .get_pending_withdrawals(&rotxn)
                .map_err(chain::Error::from)?
        };
        let slot = main_chain.slot();
        let unbundled = bundle::unbundled(pending, &info, slot);
        Ok(vec![bundle::vote(&info, slot, &unbundled)])
    }

    fn get_work(&mut self) -> Result<Work, Error> {
        let candidate = self.chain.get_candidate(MAIN_REF_CONFIRMATIONS)?;
        let body = Body {
            coinbase: self.get_coinbase(&candidate)?,
            transactions: candidate.transactions.clone(),
        };
        let header = self.chain.build_header(&candidate, &body)?;
        let leaves = vec![aux_leaf(self.chain.chain_id(), &header.hash().0)];
        let main_chain = self.chain.main_chain();
        let network = main_chain.network();
        let root = aux_root(&leaves);
        let (address, amount) = match &self.config.scruple_payout {
            Some(address) => {
                (main_chain.format_address(address), Some(DUST_FLOOR))
            }
            None => {
                let commitment = commitment_address(&self.miner_pk, &root);
                let address =
                    format_address_bech32m(network.into(), 2, &commitment);
                (address, None)
            }
        };
        let template = main_chain.call(
            "get_block_template",
            json!({
                "address": address,
                "votes": self.get_votes()?,
                "merge_mine": {
                    "miner_pk": const_hex::encode(self.miner_pk),
                    "aux_root": const_hex::encode(root),
                    "amount": amount,
                },
            }),
        )?;
        let parse_template = || {
            let block = template["block_hex"].as_str()?;
            let block = const_hex::decode(block).ok()?;
            Some((
                ScrupleBlock::from_bytes(&block).ok()?,
                template["height"].as_u64()?,
                const_hex::decode_to_array(template["seed_hash"].as_str()?)
                    .ok()?,
            ))
        };
        let (mut scruple_block, scruple_height, seed) =
            parse_template().ok_or(Error::Template)?;
        if network == Network::Devnet {
            // Devnet mines much faster than the target block time. Pretend
            // that it does not, so that its difficulty stays at the minimum.
            let spacing = NetworkParams::for_network(network.into())
                .target_block_time_secs;
            let timestamp = main_chain.tip()?.timestamp + spacing;
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |now| now.as_secs());
            if timestamp + 60 <= now + MAX_FUTURE_BLOCK_TIME {
                scruple_block.header.timestamp = timestamp;
            }
        }
        Ok(Work {
            scruple_block,
            scruple_height,
            seed,
            header,
            body,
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
        let block = Block {
            header: work.header,
            aux_proof: AuxProof(aux_proof),
            body: work.body,
        };
        tracing::info!(
            block_hash = %block.header.hash(),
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
            let is_block = hash_meets_target(&pow_hash, work.header.bits)?;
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
