//! Validates blocks and transactions, and keeps the state at the block with
//! the most work.
//!
//! A block is only acceptable while the scruple block that it refers to is in
//! scruple's active chain. If scruple reorgs, blocks that refer to abandoned
//! scruple blocks are therefore disconnected, but are not invalid: they are
//! connected again if scruple reorgs back.
//!
//! Functions that change the chain, or need scruple, block for a long time
//! and must not be called from async code.

use std::sync::Arc;

use heed::types::SerdeBincode;
use parking_lot::Mutex;
use scruple::pow::SharedVerifier;
use serde::{Deserialize, Serialize};
use sneed::{DatabaseUnique, Env, RoTxn, RwTxn, UnitKey};
use thiserror::Error;

use crate::{
    archive::{self, Archive},
    consensus::{self, MAX_BODY_SIZE, MAX_FUTURE_BLOCK_TIME, Work},
    db,
    mainchain::{self, MainChain},
    mempool::{self, MemPool},
    state::{self, InvalidBlock, InvalidTransaction, State},
    types::{
        Amount, Block, BlockHash, Body, Hash, Header, MainBlock, MainBlockHash,
        MainRef, PendingWithdrawal, Transaction, authorization,
    },
    util::{ErrorChain, unix_time},
};

#[cfg(test)]
mod tests;

/// Consecutive blocks, oldest first
type Branch = Vec<(BlockHash, Header)>;

#[derive(Debug, Error)]
pub enum Error {
    #[error("archive error")]
    Archive(#[from] archive::Error),
    #[error(transparent)]
    Db(#[from] db::Error),
    #[error(
        "scruple has to be available when a data directory is used for the \
         first time"
    )]
    FirstRun(#[source] mainchain::Error),
    #[error("block {block_hash} is invalid")]
    InvalidBlock {
        block_hash: BlockHash,
        source: Box<InvalidBlock>,
    },
    #[error("cannot build a valid block")]
    InvalidCandidate(#[source] Box<InvalidBlock>),
    #[error("block {0} is known to be invalid")]
    KnownInvalid(BlockHash),
    #[error(transparent)]
    MainChain(#[from] mainchain::Error),
    #[error("mempool error")]
    MemPool(#[from] mempool::Error),
    #[error("missing block {0}")]
    MissingParent(BlockHash),
    #[error("invalid proof of work for block {block_hash}")]
    ProofOfWork {
        block_hash: BlockHash,
        source: consensus::VerifyPowError,
    },
    #[error(
        "the scruple node does not have the RandomX seed for height {height}"
    )]
    RandomXSeed { height: u64 },
    #[error("state error")]
    State(#[from] state::Error),
    /// The block may become acceptable later
    #[error("block {block_hash} is from the future (time: {time})")]
    TimeInFuture { block_hash: BlockHash, time: u64 },
    #[error(
        "`{}` belongs to drivechain slot {stored}, so slot {slot} needs \
         another data directory",
        .db_path.display()
    )]
    WrongSlot {
        slot: u8,
        stored: u8,
        db_path: std::path::PathBuf,
    },
}

db::impl_from_db_errors!(Error);

impl Error {
    /// Whether the sender of a block misbehaved
    pub fn is_peer_fault(&self) -> bool {
        match self {
            Self::InvalidBlock { .. }
            | Self::KnownInvalid(_)
            | Self::ProofOfWork { .. } => true,
            Self::Archive(_)
            | Self::Db(_)
            | Self::FirstRun(_)
            | Self::InvalidCandidate(_)
            | Self::MainChain(_)
            | Self::MemPool(_)
            | Self::MissingParent(_)
            | Self::RandomXSeed { .. }
            | Self::State(_)
            | Self::TimeInFuture { .. }
            | Self::WrongSlot { .. } => false,
        }
    }

    /// Whether this node cannot continue
    pub fn is_fatal(&self) -> bool {
        match self {
            Self::MainChain(err) => err.is_fatal(),
            Self::Archive(_)
            | Self::Db(_)
            | Self::FirstRun(_)
            | Self::MemPool(_)
            | Self::State(_)
            | Self::WrongSlot { .. } => true,
            Self::InvalidBlock { .. }
            | Self::InvalidCandidate(_)
            | Self::KnownInvalid(_)
            | Self::MissingParent(_)
            | Self::ProofOfWork { .. }
            | Self::RandomXSeed { .. }
            | Self::TimeInFuture { .. } => false,
        }
    }
}

#[derive(Debug, Error)]
pub enum SubmitTransactionError {
    #[error(transparent)]
    Chain(#[from] Error),
    #[error(transparent)]
    Rejected(#[from] mempool::Rejected),
    #[error("invalid transaction")]
    Invalid(#[from] InvalidTransaction),
}

impl<E> From<E> for SubmitTransactionError
where
    db::Error: From<E>,
{
    fn from(err: E) -> Self {
        Self::Chain(db::Error::from(err).into())
    }
}

/// Tip of the active chain
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Tip {
    pub hash: BlockHash,
    pub height: u32,
    pub total_work: Work,
}

/// Transactions that can be mined, and what the block needs to refer to
#[derive(Clone, Debug)]
pub struct Candidate {
    pub height: u32,
    pub prev_side_hash: Option<BlockHash>,
    pub main_ref: MainRef,
    pub time: u64,
    pub bits: u32,
    pub transactions: Vec<Transaction>,
    pub fees: Amount,
    /// Number of deposits that the block credits
    pub deposits: usize,
}

/// Scruple blocks with their hashes, oldest first
type MainBlocks = Vec<(MainBlockHash, MainBlock)>;

#[derive(Clone)]
pub struct Chain {
    env: Env<heed::WithoutTls>,
    archive: Archive,
    mempool: MemPool,
    state: State,
    main_chain: MainChain,
    pow_verifier: Arc<SharedVerifier>,
    chain_id: Hash,
    /// Held while changing the active chain
    lock: Arc<Mutex<()>>,
}

/// Room for everything in a body that is not a transaction, which is mostly the
/// coinbase
const RESERVED_BODY_SIZE: usize = 16 * 1024;

/// Choose the valid transactions that pay the most, and return their total
/// fees as well. `open_bundle` has the withdrawals of the bundle that the block
/// can add one to, or is `None` if it cannot.
pub(crate) fn select_transactions(
    transactions: Vec<(Transaction, Amount)>,
    open_bundle: Option<&[PendingWithdrawal]>,
) -> (Vec<Transaction>, Amount) {
    let (withdrawals, mut transactions): (Vec<_>, Vec<_>) = transactions
        .into_iter()
        .partition(|(transaction, _)| transaction.withdrawal.is_some());
    if let Some(bundle) = open_bundle {
        // Only one can be included, so its fee matters more than its size
        let best = withdrawals
            .into_iter()
            .filter(|(transaction, _)| {
                bundle.iter().all(|other| {
                    Some(other.withdrawal) != transaction.withdrawal
                })
            })
            .max_by_key(|(_, fee)| *fee);
        transactions.extend(best);
    }
    let mut transactions: Vec<_> = transactions
        .into_iter()
        .map(|(transaction, fee)| {
            let size = transaction.canonical_size().unwrap_or(usize::MAX);
            (transaction, fee, size)
        })
        .collect();
    // Miners prefer transactions that pay more for their size
    transactions.sort_by_key(|(_, fee, size)| {
        let rate = u128::from(fee.to_grains()) * 1_000_000 / *size as u128;
        std::cmp::Reverse(rate)
    });
    let mut remaining_size = MAX_BODY_SIZE - RESERVED_BODY_SIZE;
    let mut fees = Amount::ZERO;
    let transactions = transactions
        .into_iter()
        .filter_map(|(transaction, fee, size)| {
            let total_fees = fees.checked_add(fee)?;
            remaining_size = remaining_size.checked_sub(size)?;
            fees = total_fees;
            Some(transaction)
        })
        .collect();
    (transactions, fees)
}

impl Chain {
    pub const NUM_DBS: u32 =
        Archive::NUM_DBS + MemPool::NUM_DBS + State::NUM_DBS + 1;

    /// Bounds the response to a request for blocks. At least one block is
    /// always included.
    const BLOCKS_AFTER_MAX_SIZE: u64 = MAX_BODY_SIZE as u64;

    const BLOCKS_AFTER_MAX_LEN: usize = 500;

    /// Scruple has to be available the first time. Afterwards, the database
    /// remembers the chain that it belongs to.
    pub fn new(
        env: Env<heed::WithoutTls>,
        source: mainchain::Source,
    ) -> Result<Self, Error> {
        // These check the version of the database
        let archive = Archive::new(&env)?;
        let mempool = MemPool::new(&env)?;
        let state = State::new(&env)?;

        let slot = source.slot;
        let mut rwtxn = env.write_txn()?;
        // Hash of scruple's genesis block, and our drivechain slot
        let peg: DatabaseUnique<UnitKey, SerdeBincode<(MainBlockHash, u8)>> =
            DatabaseUnique::create(&env, &mut rwtxn, "peg")?;
        let stored = peg.try_get(&rwtxn, &())?;
        rwtxn.commit()?;
        let main_chain = match stored {
            Some((_, stored)) if stored != slot => {
                return Err(Error::WrongSlot {
                    slot,
                    stored,
                    db_path: env.path().to_path_buf(),
                });
            }
            Some((genesis, _)) => {
                let main_chain = MainChain::new(source, Some(genesis))?;
                match main_chain.tip() {
                    Err(err) if err.is_fatal() => return Err(err.into()),
                    Err(err) => {
                        tracing::warn!(
                            "starting without scruple: {:#}",
                            ErrorChain::new(&err),
                        )
                    }
                    Ok(_) => (),
                }
                main_chain
            }
            None => {
                let main_chain =
                    MainChain::new(source, None).map_err(Error::FirstRun)?;
                let mut rwtxn = env.write_txn()?;
                peg.put(&mut rwtxn, &(), &(main_chain.genesis(), slot))?;
                rwtxn.commit()?;
                main_chain
            }
        };
        let chain_id = consensus::chain_id(main_chain.genesis(), slot);
        Ok(Self {
            archive,
            mempool,
            state,
            env,
            main_chain,
            pow_verifier: Arc::new(SharedVerifier::new()),
            chain_id,
            lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn env(&self) -> &Env<heed::WithoutTls> {
        &self.env
    }

    pub fn archive(&self) -> &Archive {
        &self.archive
    }

    pub fn mempool(&self) -> &MemPool {
        &self.mempool
    }

    pub fn state(&self) -> &State {
        &self.state
    }

    pub fn main_chain(&self) -> &MainChain {
        &self.main_chain
    }

    pub fn chain_id(&self) -> &Hash {
        &self.chain_id
    }

    pub fn try_get_tip(&self, rotxn: &RoTxn) -> Result<Option<Tip>, Error> {
        let Some((height, hash)) = self.state.try_get_tip(rotxn)? else {
            return Ok(None);
        };
        Ok(Some(Tip {
            hash,
            height,
            total_work: self.archive.get_total_work(rotxn, Some(hash))?,
        }))
    }

    /// Hashes that let a peer find out which of our blocks it has.
    /// `synced` is the last block that the peer sent, if any. It may be part
    /// of a branch that does not have enough work yet to be active.
    pub fn get_block_locator(
        &self,
        rotxn: &RoTxn,
        synced: Option<BlockHash>,
    ) -> Result<Vec<BlockHash>, Error> {
        let mut locator = Vec::from_iter(synced);
        if let Some((mut height, _)) = self.state.try_get_tip(rotxn)? {
            let mut step = 1;
            loop {
                locator.extend(self.state.try_get_block_hash(rotxn, height)?);
                if height == 0 {
                    break;
                }
                height = height.saturating_sub(step);
                step = step.saturating_mul(2);
            }
        }
        Ok(locator)
    }

    /// Height of a block, if it is in the active chain
    pub fn try_get_active_height(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Option<u32>, Error> {
        let Some(height) = self.archive.try_get_height(rotxn, block_hash)?
        else {
            return Ok(None);
        };
        let active = self.state.try_get_block_hash(rotxn, height)?;
        Ok((active == Some(block_hash)).then_some(height))
    }

    /// The first active blocks after the first active block in `locator`
    pub fn get_blocks_after(
        &self,
        rotxn: &RoTxn,
        locator: &[BlockHash],
    ) -> Result<Vec<Block>, Error> {
        let mut height = 0;
        for block_hash in locator {
            if let Some(active) =
                self.try_get_active_height(rotxn, *block_hash)?
            {
                height = active + 1;
                break;
            }
        }
        let mut blocks = Vec::new();
        let mut size = 0;
        while blocks.len() < Self::BLOCKS_AFTER_MAX_LEN
            && size < Self::BLOCKS_AFTER_MAX_SIZE
            && let Some(block_hash) =
                self.state.try_get_block_hash(rotxn, height)?
        {
            let block = self
                .archive
                .try_get_block(rotxn, block_hash)?
                .ok_or(archive::Error::NoHeader(block_hash))?;
            size += bincode::serialized_size(&block).unwrap_or(u64::MAX);
            blocks.push(block);
            height += 1;
        }
        Ok(blocks)
    }

    fn mark_invalid(&self, block_hash: BlockHash) -> Result<(), Error> {
        let mut rwtxn = self.env.write_txn()?;
        self.archive.invalidate_block(&mut rwtxn, block_hash)?;
        rwtxn.commit()?;
        Ok(())
    }

    /// Validate everything about a block that does not depend on the state,
    /// and store it. The active chain does not change.
    /// Returns `false` if the block was stored before.
    pub fn store_block(&self, block: &Block) -> Result<bool, Error> {
        let Block {
            header,
            aux_proof,
            body,
        } = block;
        let block_hash = block.hash();
        let invalid = |source: InvalidBlock| Error::InvalidBlock {
            block_hash,
            source: Box::new(source),
        };
        {
            let rotxn = self.env.read_txn()?;
            if self.archive.contains(&rotxn, block_hash)? {
                return Ok(false);
            }
            if self.archive.is_invalid(&rotxn, block_hash)? {
                return Err(Error::KnownInvalid(block_hash));
            }
            if let Some(parent) = header.prev_side_hash {
                if self.archive.is_invalid(&rotxn, parent)? {
                    return Err(invalid(InvalidBlock::Parent(parent)));
                }
                if !self.archive.contains(&rotxn, parent)? {
                    return Err(Error::MissingParent(parent));
                }
            }
            let expected_bits =
                self.archive.next_bits(&rotxn, header.prev_side_hash)?;
            if header.bits != expected_bits {
                return Err(invalid(InvalidBlock::Bits {
                    bits: header.bits,
                    expected: expected_bits,
                }));
            }
            let time = u64::from(header.time);
            if let Some(median) = self
                .archive
                .median_time_past(&rotxn, header.prev_side_hash)?
                && time <= median
            {
                return Err(invalid(InvalidBlock::Time { time, median }));
            }
            if time > unix_time() + MAX_FUTURE_BLOCK_TIME {
                return Err(Error::TimeInFuture { block_hash, time });
            }
        }
        // Whoever relayed the block may have replaced the body or the proof,
        // so failing these does not make the block itself invalid
        if body.compute_merkle_root() != header.merkle_root {
            return Err(invalid(InvalidBlock::MerkleRoot));
        }
        let main_height = aux_proof.0.height;
        let seed = self.main_chain.randomx_seed(main_height)?.ok_or(
            Error::RandomXSeed {
                height: main_height,
            },
        )?;
        let () = consensus::verify_pow(
            &self.pow_verifier,
            &self.chain_id,
            header.hash(),
            header.bits,
            aux_proof,
            seed,
        )
        .map_err(|source| Error::ProofOfWork { block_hash, source })?;
        // Whatever fails from here on makes the block invalid forever.
        // Creating such blocks costs work, so remembering them is cheap.
        let size = body.canonical_size().unwrap_or(usize::MAX);
        let validated = if size > MAX_BODY_SIZE {
            Err(InvalidBlock::BodyTooLarge { size })
        } else {
            authorization::verify_block(block).map_err(InvalidBlock::from)
        };
        if let Err(err) = validated {
            let () = self.mark_invalid(block_hash)?;
            return Err(invalid(err));
        }
        let mut rwtxn = self.env.write_txn()?;
        // Another thread may have stored the block, or invalidated the
        // parent, in the meantime
        if self.archive.contains(&rwtxn, block_hash)? {
            return Ok(false);
        }
        if let Some(parent) = header.prev_side_hash
            && !self.archive.contains(&rwtxn, parent)?
        {
            return Err(Error::MissingParent(parent));
        }
        self.archive.put_block(&mut rwtxn, block)?;
        rwtxn.commit()?;
        Ok(true)
    }

    /// Get a scruple block from the archive, or else from scruple
    fn get_main_block(&self, hash: MainBlockHash) -> Result<MainBlock, Error> {
        {
            let rotxn = self.env.read_txn()?;
            if let Some(main_block) =
                self.archive.try_get_main_block(&rotxn, hash)?
            {
                return Ok(main_block);
            }
        }
        let main_block = self.main_chain.main_block(hash)?;
        let mut rwtxn = self.env.write_txn()?;
        self.archive.put_main_block(&mut rwtxn, hash, &main_block)?;
        rwtxn.commit()?;
        Ok(main_block)
    }

    /// The scruple blocks after `parent_ref` (or else after scruple's genesis
    /// block), up to and including `main_ref`, which must be active.
    ///
    /// Whoever mined the parent may have made up `parent_ref`, so scruple must
    /// not be asked for it before knowing that it is active.
    fn get_main_blocks(
        &self,
        parent_ref: Option<MainRef>,
        main_ref: MainRef,
    ) -> Result<Result<MainBlocks, InvalidBlock>, Error> {
        let start_height = parent_ref.map_or(0, |parent_ref| parent_ref.height);
        if main_ref.height < start_height {
            return Ok(Err(InvalidBlock::MainRef));
        }
        if let Some(parent_ref) = parent_ref
            && parent_ref != main_ref
            && !self.main_chain.is_active(parent_ref)?
        {
            // Scruple may have switched to another chain in the meantime, in
            // which case this says nothing about the block
            return if self.main_chain.is_active(main_ref)? {
                Ok(Err(InvalidBlock::MainRef))
            } else {
                Err(mainchain::Error::NotActive(main_ref.hash).into())
            };
        }
        let mut main_blocks = Vec::new();
        let mut cursor = main_ref.hash;
        for height in (start_height + 1..=main_ref.height).rev() {
            let main_block = self.get_main_block(cursor)?;
            if main_block.height != u64::from(height) {
                return Ok(Err(InvalidBlock::MainRef));
            }
            let prev_hash = main_block.prev_hash;
            main_blocks.push((cursor, main_block));
            cursor = prev_hash;
        }
        if let Some(parent_ref) = parent_ref
            && parent_ref.hash != cursor
        {
            return Ok(Err(InvalidBlock::MainRef));
        }
        main_blocks.reverse();
        Ok(Ok(main_blocks))
    }

    /// The last ancestor of a block (or the block itself) that refers to a
    /// scruple block in scruple's active chain
    fn last_active_ancestor(
        &self,
        block_hash: Option<BlockHash>,
    ) -> Result<Option<BlockHash>, Error> {
        let mut cursor = block_hash;
        let mut inactive = None;
        while let Some(block_hash) = cursor {
            let header = {
                let rotxn = self.env.read_txn()?;
                self.archive.get_header(&rotxn, block_hash)?
            };
            // Consecutive blocks often refer to the same scruple block
            if inactive != Some(header.main_ref) {
                if self.main_chain.is_active(header.main_ref)? {
                    break;
                }
                inactive = Some(header.main_ref);
            }
            cursor = header.prev_side_hash;
        }
        Ok(cursor)
    }

    /// The block that should be the tip
    fn select_tip(
        &self,
        tip: Option<BlockHash>,
    ) -> Result<Option<BlockHash>, Error> {
        // A tip that scruple abandoned must be disconnected in any case
        let mut best = self.last_active_ancestor(tip)?;
        let (mut best_work, mut leaves) = {
            let rotxn = self.env.read_txn()?;
            let best_work = self.archive.get_total_work(&rotxn, best)?;
            let mut leaves = Vec::new();
            for leaf in self.archive.leaves(&rotxn)? {
                let work = self.archive.get_total_work(&rotxn, Some(leaf))?;
                leaves.push((work, leaf));
            }
            (best_work, leaves)
        };
        leaves.sort_unstable();
        while let Some((leaf_work, leaf)) = leaves.pop()
            && leaf_work > best_work
        {
            let candidate = self.last_active_ancestor(Some(leaf))?;
            let rotxn = self.env.read_txn()?;
            let work = self.archive.get_total_work(&rotxn, candidate)?;
            if work > best_work {
                best = candidate;
                best_work = work;
            }
        }
        Ok(best)
    }

    /// Blocks after the active chain, up to `block_hash`, oldest first
    fn get_inactive_branch(
        &self,
        rotxn: &RoTxn,
        block_hash: Option<BlockHash>,
    ) -> Result<(Option<BlockHash>, Branch), Error> {
        let mut branch = Vec::new();
        let mut cursor = block_hash;
        while let Some(block_hash) = cursor {
            if self.try_get_active_height(rotxn, block_hash)?.is_some() {
                break;
            }
            let header = self.archive.get_header(rotxn, block_hash)?;
            cursor = header.prev_side_hash;
            branch.push((block_hash, header));
        }
        branch.reverse();
        Ok((cursor, branch))
    }

    fn disconnect_tip(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
    ) -> Result<Body, Error> {
        let body = self.archive.get_body(rwtxn, block_hash)?;
        self.state.disconnect_tip(rwtxn, block_hash, &body)?;
        tracing::info!(%block_hash, "disconnected");
        Ok(body)
    }

    /// This must be called after disconnecting blocks, once for all of them
    fn restore_frontier(&self, rwtxn: &mut RwTxn) -> Result<(), Error> {
        self.state.restore_frontier(rwtxn, |rotxn, block_hash| {
            Ok(self.archive.get_body(rotxn, block_hash)?)
        })
    }

    /// Delete transactions that are not valid any more, after adding those of
    /// disconnected blocks
    fn update_mempool_after_reorg(
        &self,
        rwtxn: &mut RwTxn,
        disconnected: Vec<Transaction>,
    ) -> Result<(), Error> {
        let accepts_withdrawals = self.state.accepts_withdrawals(rwtxn)?;
        for transaction in disconnected {
            if self
                .state
                .validate_transaction(rwtxn, &transaction)?
                .is_ok()
            {
                let _: Result<bool, _> = self.mempool.insert(
                    rwtxn,
                    &transaction,
                    accepts_withdrawals,
                )?;
            }
        }
        for transaction in self.mempool.take_all(rwtxn)? {
            if let Err(err) =
                self.state.validate_transaction(rwtxn, &transaction)?
            {
                let txid = transaction.txid();
                tracing::debug!(
                    %txid,
                    "deleting transaction from mempool: {:#}",
                    ErrorChain::new(&err),
                );
                self.mempool.delete(rwtxn, txid)?;
            }
        }
        Ok(())
    }

    /// Make the best stored block the tip, reorganizing if necessary.
    /// Returns `true` if the tip changed.
    ///
    /// This must be called after storing blocks, and whenever scruple's tip
    /// changes.
    pub fn activate_best_chain(&self) -> Result<bool, Error> {
        let _lock = self.lock.lock();
        let get_tip = || -> Result<Option<BlockHash>, Error> {
            let rotxn = self.env.read_txn()?;
            Ok(self.state.try_get_tip(&rotxn)?.map(|(_, hash)| hash))
        };
        let initial_tip = get_tip()?;
        loop {
            let tip = get_tip()?;
            let new_tip = self.select_tip(tip)?;
            if new_tip == tip {
                return Ok(tip != initial_tip);
            }
            let (fork, branch, fork_ref) = {
                let rotxn = self.env.read_txn()?;
                let (fork, branch) =
                    self.get_inactive_branch(&rotxn, new_tip)?;
                let fork_ref = fork
                    .map(|fork| self.archive.get_header(&rotxn, fork))
                    .transpose()?
                    .map(|header| header.main_ref);
                (fork, branch, fork_ref)
            };
            // Ask scruple for everything that is needed before starting to
            // change the state.
            //
            // Start with the last block, which refers to an active scruple
            // block. A valid block's parent does as well, so scruple is never
            // asked for a block that it does not have. That would fail without
            // telling which block is invalid, and again on every attempt.
            let parent_refs: Vec<_> = std::iter::once(fork_ref)
                .chain(branch.iter().map(|(_, header)| Some(header.main_ref)))
                .collect();
            let mut invalid = None;
            let mut connect = Vec::with_capacity(branch.len());
            for ((block_hash, header), parent_ref) in
                branch.into_iter().zip(parent_refs).rev()
            {
                let main_ref = header.main_ref;
                let main_block = self.get_main_block(main_ref.hash)?;
                let main_blocks = self.get_main_blocks(parent_ref, main_ref)?;
                let main_blocks =
                    if main_block.height != u64::from(main_ref.height) {
                        Err(InvalidBlock::MainRef)
                    } else {
                        main_blocks
                    };
                match main_blocks {
                    Ok(main_blocks) => {
                        connect.push((block_hash, header, main_blocks))
                    }
                    Err(err) => {
                        invalid = Some((block_hash, err));
                        break;
                    }
                }
            }
            connect.reverse();
            if invalid.is_none() {
                invalid = self.reorg(fork, connect)?;
            }
            if let Some((block_hash, err)) = invalid {
                tracing::warn!(
                    %block_hash,
                    "invalid block: {:#}",
                    ErrorChain::new(&err),
                );
                let () = self.mark_invalid(block_hash)?;
            }
        }
    }

    /// Disconnect blocks until `fork` is the tip, and connect the specified
    /// blocks. If one of them is invalid, returns the block, and leaves
    /// everything as it was.
    fn reorg(
        &self,
        fork: Option<BlockHash>,
        connect: Vec<(BlockHash, Header, MainBlocks)>,
    ) -> Result<Option<(BlockHash, InvalidBlock)>, Error> {
        let mut rwtxn = self.env.write_txn()?;
        let mut disconnected = Vec::new();
        while let Some((_, tip)) = self.state.try_get_tip(&rwtxn)?
            && Some(tip) != fork
        {
            let body = self.disconnect_tip(&mut rwtxn, tip)?;
            disconnected.extend(body.transactions);
        }
        self.restore_frontier(&mut rwtxn)?;
        for (block_hash, header, main_blocks) in &connect {
            let body = self.archive.get_body(&rwtxn, *block_hash)?;
            match self.state.connect_block(
                &mut rwtxn,
                *block_hash,
                header,
                &body,
                main_blocks,
            ) {
                Ok(()) => (),
                Err(state::Error::InvalidBlock(err)) => {
                    drop(rwtxn);
                    return Ok(Some((*block_hash, err)));
                }
                Err(err) => return Err(err.into()),
            }
            self.mempool.connect_block(&mut rwtxn, &body)?;
        }
        if !disconnected.is_empty() {
            self.update_mempool_after_reorg(&mut rwtxn, disconnected)?;
        }
        let height = self.state.try_get_tip(&rwtxn)?.map(|(height, _)| height);
        rwtxn.commit()?;
        if let Some((block_hash, header, _)) = connect.last() {
            tracing::info!(
                %block_hash,
                height,
                scruple_height = header.main_ref.height,
                "new tip",
            );
        }
        Ok(None)
    }

    /// Invalidate a block and its descendants, and switch to the best of the
    /// remaining blocks.
    pub fn invalidate_block(&self, block_hash: BlockHash) -> Result<(), Error> {
        {
            let _lock = self.lock.lock();
            let mut rwtxn = self.env.write_txn()?;
            let mut disconnected = Vec::new();
            if let Some(invalid_height) =
                self.try_get_active_height(&rwtxn, block_hash)?
            {
                while let Some((height, tip)) =
                    self.state.try_get_tip(&rwtxn)?
                    && height >= invalid_height
                {
                    let body = self.disconnect_tip(&mut rwtxn, tip)?;
                    disconnected.extend(body.transactions);
                }
                self.restore_frontier(&mut rwtxn)?;
            }
            self.archive.invalidate_block(&mut rwtxn, block_hash)?;
            self.update_mempool_after_reorg(&mut rwtxn, disconnected)?;
            rwtxn.commit()?;
        }
        let _: bool = self.activate_best_chain()?;
        Ok(())
    }

    /// Validate a transaction and add it to the mempool.
    /// Returns `false` if it was already present.
    pub fn submit_transaction(
        &self,
        transaction: &Transaction,
    ) -> Result<bool, SubmitTransactionError> {
        let txid = transaction.txid();
        {
            let rotxn = self.env.read_txn()?;
            if self.mempool.contains(&rotxn, txid).map_err(Error::from)? {
                return Ok(false);
            }
            // Verifying the proof is much more expensive than this
            let _fee: Amount = self
                .state
                .validate_transaction(&rotxn, transaction)
                .map_err(Error::from)??;
            let _conflicts = self
                .mempool
                .check_policy(
                    &rotxn,
                    transaction,
                    self.state
                        .accepts_withdrawals(&rotxn)
                        .map_err(Error::from)?,
                )
                .map_err(Error::from)??;
        }
        let () = authorization::verify_transaction(transaction)
            .map_err(InvalidTransaction::from)?;
        let mut rwtxn = self.env.write_txn()?;
        // The state may have changed in the meantime
        let _fee: Amount = self
            .state
            .validate_transaction(&rwtxn, transaction)
            .map_err(Error::from)??;
        let accepts_withdrawals = self
            .state
            .accepts_withdrawals(&rwtxn)
            .map_err(Error::from)?;
        let inserted = self
            .mempool
            .insert(&mut rwtxn, transaction, accepts_withdrawals)
            .map_err(Error::from)??;
        rwtxn.commit()?;
        Ok(inserted)
    }

    /// The withdrawals that scruple should pay next, oldest first, without
    /// those that it paid already in blocks that the tip does not refer to yet
    pub fn get_unpaid_bundle(&self) -> Result<Vec<PendingWithdrawal>, Error> {
        let (tip, tip_ref) = {
            let rotxn = self.env.read_txn()?;
            if self.state.get_bundle(&rotxn)?.is_empty() {
                return Ok(Vec::new());
            }
            let Some((_, tip)) = self.state.try_get_tip(&rotxn)? else {
                return Ok(Vec::new());
            };
            (tip, self.archive.get_header(&rotxn, tip)?.main_ref)
        };
        let main_tip = self.main_chain.tip()?.main_ref;
        let main_blocks = self
            .get_main_blocks(Some(tip_ref), main_tip)?
            .map_err(|err| Error::InvalidCandidate(Box::new(err)))?;
        let rotxn = self.env.read_txn()?;
        if self.state.try_get_tip(&rotxn)?.map(|(_, tip)| tip) != Some(tip) {
            return Err(state::Error::NotTip(tip.0).into());
        }
        Ok(self.state.get_unpaid_bundle(&rotxn, &main_blocks)?)
    }

    /// What a block on top of the tip should contain. The block will refer to
    /// a scruple block that has `confirmations` blocks after it, unless the
    /// tip refers to a later one already.
    pub fn get_candidate(
        &self,
        confirmations: u32,
    ) -> Result<Candidate, Error> {
        let main_tip = self.main_chain.tip()?.main_ref;
        let rotxn = self.env.read_txn()?;
        let tip = self.state.try_get_tip(&rotxn)?;
        let height = tip.map_or(0, |(height, _)| height + 1);
        let parent = tip
            .map(|(_, parent)| {
                let header = self.archive.get_header(&rotxn, parent)?;
                Ok::<_, Error>((parent, header))
            })
            .transpose()?;
        let bits = self
            .archive
            .next_bits(&rotxn, parent.as_ref().map(|(hash, _)| *hash))?;
        let median_time = self
            .archive
            .median_time_past(&rotxn, parent.as_ref().map(|(hash, _)| *hash))?;
        drop(rotxn);
        let main_ref = {
            let height = main_tip.height.saturating_sub(confirmations);
            match &parent {
                Some((_, parent)) if parent.main_ref.height >= height => {
                    parent.main_ref
                }
                _ => {
                    let hash = self
                        .main_chain
                        .active_hash(height.into())?
                        .ok_or(mainchain::Error::NotActive(main_tip.hash))?;
                    MainRef { height, hash }
                }
            }
        };
        let prev_side_hash = parent.as_ref().map(|(hash, _)| *hash);
        let main_blocks = self
            .get_main_blocks(
                parent.as_ref().map(|(_, parent)| parent.main_ref),
                main_ref,
            )?
            .map_err(|err| Error::InvalidCandidate(Box::new(err)))?;
        let rotxn = self.env.read_txn()?;
        if self.state.try_get_tip(&rotxn)?.map(|(_, tip)| tip) != prev_side_hash
        {
            return Err(state::Error::NotTip(
                prev_side_hash.unwrap_or_default().0,
            )
            .into());
        }
        let open_bundle =
            self.state.get_open_bundle(&rotxn, height, &main_blocks)?;
        let mut transactions = Vec::new();
        for transaction in self.mempool.take_all(&rotxn)? {
            if let Ok(fee) =
                self.state.validate_transaction(&rotxn, &transaction)?
            {
                transactions.push((transaction, fee));
            }
        }
        drop(rotxn);
        let deposits = main_blocks
            .iter()
            .flat_map(|(hash, block)| {
                (0u32..).zip(&block.deposits).filter(|(index, deposit)| {
                    deposit.note(*hash, *index).is_some()
                })
            })
            .count();
        let mut time = unix_time();
        if let Some(median_time) = median_time {
            time = time.max(median_time + 1);
        }
        let (transactions, fees) =
            select_transactions(transactions, open_bundle.as_deref());
        Ok(Candidate {
            height,
            prev_side_hash,
            main_ref,
            time,
            bits,
            transactions,
            fees,
            deposits,
        })
    }

    /// Complete a block for which `body` was built from `candidate`.
    /// Fails if the tip changed since.
    pub fn build_header(
        &self,
        candidate: &Candidate,
        body: &Body,
    ) -> Result<Header, Error> {
        let Candidate {
            height,
            prev_side_hash,
            main_ref,
            time,
            bits,
            transactions: _,
            fees: _,
            deposits: _,
        } = *candidate;
        let parent_ref = {
            let rotxn = self.env.read_txn()?;
            prev_side_hash
                .map(|parent| self.archive.get_header(&rotxn, parent))
                .transpose()?
                .map(|parent| parent.main_ref)
        };
        let mut header = Header {
            prev_side_hash,
            main_ref,
            // Enough until 2106
            time: u32::try_from(time).unwrap_or(u32::MAX),
            bits,
            merkle_root: body.compute_merkle_root(),
            orchard_root: crate::types::orchard::Anchor::empty_tree(),
        };
        let invalid =
            |source: InvalidBlock| Error::InvalidCandidate(Box::new(source));
        let main_blocks = self
            .get_main_blocks(parent_ref, main_ref)?
            .map_err(invalid)?;
        let rwtxn = self.env.write_txn()?;
        if self.state.try_get_tip(&rwtxn)?.map(|(_, tip)| tip) != prev_side_hash
        {
            return Err(state::Error::NotTip(
                prev_side_hash.unwrap_or_default().0,
            )
            .into());
        }
        header.orchard_root = self
            .state
            .compute_orchard_root(rwtxn, height, body, &main_blocks)
            .map_err(|err| match err {
                state::Error::InvalidBlock(err) => invalid(err),
                err => err.into(),
            })?;
        Ok(header)
    }
}
