//! Builds the blocks that we want to be mined, by ourselves or by a pool

use serde_json::Value;
use thiserror::Error;

use crate::{
    bundle,
    chain::{self, Candidate, Chain},
    mainchain,
    types::{Amount, Block, BlockHash, Body, Coinbase, Header, orchard},
    wallet::{self, Wallet},
};

/// Number of scruple blocks that must follow the scruple block that we refer
/// to, so that short scruple reorgs do not disconnect our blocks
pub(crate) const MAIN_REF_CONFIRMATIONS: u32 = 6;

#[derive(Debug, Error)]
pub enum Error {
    #[error("blockchain error")]
    Chain(#[from] chain::Error),
    #[error("failed to create coinbase")]
    CoinbaseBuild(#[from] orchard::BuildError),
    #[error("failed to create coinbase output")]
    CoinbaseOutput(#[from] orchard::OutputError),
    #[error(transparent)]
    MainChain(#[from] mainchain::Error),
    #[error("wallet error")]
    Wallet(#[from] wallet::Error),
}

/// How long to keep the time of a block that is being mined. Changing it
/// changes the block, which interrupts the miners of a pool.
const TIME_REFRESH_SECS: u64 = 10;

/// Creating a coinbase takes a while, so it is reused as long as possible
struct CachedCoinbase {
    prev_side_hash: Option<BlockHash>,
    fees: Amount,
    coinbase: Coinbase,
}

/// A block that is complete except for its proof of work
#[derive(Clone, Debug)]
pub struct BlockTemplate {
    pub header: Header,
    pub body: Body,
    /// What the block pays its miner
    pub reward: Amount,
    /// Number of deposits that the block credits
    pub deposits: usize,
}

impl BlockTemplate {
    pub fn into_block(self, aux_proof: crate::types::AuxProof) -> Block {
        Block {
            header: self.header,
            aux_proof,
            body: self.body,
        }
    }
}

pub struct BlockBuilder {
    chain: Chain,
    coinbase: Option<CachedCoinbase>,
    /// Time of the last block, and its parent
    time: Option<(Option<BlockHash>, u64)>,
    /// Receives the fees
    wallet: Wallet,
}

impl BlockBuilder {
    pub fn new(chain: Chain, wallet: Wallet) -> Self {
        Self {
            chain,
            coinbase: None,
            time: None,
            wallet,
        }
    }

    pub fn chain(&self) -> &Chain {
        &self.chain
    }

    /// Pays the fees to a shielded output of the wallet
    fn get_coinbase(
        &mut self,
        candidate: &Candidate,
    ) -> Result<Coinbase, Error> {
        let Candidate {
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
            self.wallet.get_internal_address()?,
            orchard::NoteValue::from_raw(fees.to_grains()),
        )?;
        let (bundle, _metadata) =
            builder.build(&mut rng)?.expect("the bundle has an output");
        let bundle = bundle.create_proof(&mut rng)?;
        let sighash = Coinbase::sighash(prev_side_hash, &bundle);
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

    /// The next block. Returns the same block again unless something changed,
    /// or its time is too old.
    pub fn build(&mut self) -> Result<BlockTemplate, Error> {
        let mut candidate = self.chain.get_candidate(MAIN_REF_CONFIRMATIONS)?;
        match self.time {
            Some((parent, time))
                if parent == candidate.prev_side_hash
                    && candidate.time.saturating_sub(time)
                        < TIME_REFRESH_SECS =>
            {
                candidate.time = time;
            }
            _ => self.time = Some((candidate.prev_side_hash, candidate.time)),
        }
        self.complete(candidate)
    }

    pub(crate) fn complete(
        &mut self,
        candidate: Candidate,
    ) -> Result<BlockTemplate, Error> {
        let body = Body {
            coinbase: self.get_coinbase(&candidate)?,
            transactions: candidate.transactions.clone(),
        };
        let header = self.chain.build_header(&candidate, &body)?;
        Ok(BlockTemplate {
            header,
            body,
            reward: candidate.fees,
            deposits: candidate.deposits,
        })
    }

    /// How a scruple block should vote on the withdrawal bundles of our slot
    pub fn vote(&self) -> Result<Value, Error> {
        let main_chain = self.chain.main_chain();
        // Must come first: a bundle that scruple pays in the meantime is either
        // still owed here, or paid by the blocks that are looked at next
        let info = main_chain.drivechain_info()?;
        let withdrawals = self.chain.get_unpaid_bundle()?;
        let slot = main_chain.slot();
        let to_approve = bundle::to_approve(&withdrawals, &info, slot);
        Ok(bundle::vote(&info, slot, to_approve.as_ref()))
    }
}
