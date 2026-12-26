//! State of the active chain

use fallible_iterator::FallibleIterator as _;
use futures::Stream;
use heed::{
    byteorder::BigEndian,
    types::{SerdeBincode, U32, U64},
};
use serde::{Deserialize, Serialize};
use sneed::{DatabaseUnique, RoTxn, RwTxn, UnitKey};

use crate::{
    bundle,
    consensus::{MAX_BODY_SIZE, WITHDRAWAL_WINDOW},
    db::{IncompatibleVersion, MIN_DB_VERSION},
    types::{
        Amount, AmountOverflowError, BlockHash, Body, Deposit, Header,
        MIN_WITHDRAWAL_PAYOUT, MainBlock, MainBlockHash, Payout,
        PendingWithdrawal, Transaction, Txid, VERSION, Version,
        orchard as types_orchard, program,
    },
    util::Watchable,
};

pub mod error;
pub use error::{
    Error, InvalidAnchor, InvalidBlock, InvalidBundle, InvalidTransaction,
};
mod orchard;
pub use orchard::{FRONTIER_INTERVAL, Orchard};

#[cfg(test)]
mod tests;

/// A deposit that a block credited
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct CreditedDeposit {
    pub main_block: MainBlockHash,
    /// Position among the scruple block's deposits
    pub index: u32,
    pub deposit: Deposit,
}

impl CreditedDeposit {
    /// `None` if the deposit cannot be credited to anyone
    pub fn note(&self) -> Option<types_orchard::Note> {
        self.deposit.note(self.main_block, self.index)
    }
}

/// Effects of a block, other than those that can be read from its body
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct BlockEffects {
    /// Deposits whose notes were appended to the note commitment tree, before
    /// those of the body
    pub deposits: Vec<CreditedDeposit>,
    /// Withdrawals that were paid by scruple, oldest first
    pub settled: Vec<PendingWithdrawal>,
}

/// Whether a scruple payout is the one that a withdrawal waits for
fn is_paid_by(pending: &PendingWithdrawal, payout: &Payout) -> bool {
    pending.withdrawal.receiver == payout.receiver
        && pending.withdrawal.payout == payout.value
}

fn append(
    frontier: &mut types_orchard::Frontier,
    cmx: &types_orchard::ExtractedNoteCommitment,
) -> Result<(), Error> {
    if frontier.append(cmx) {
        Ok(())
    } else {
        Err(InvalidBlock::NoteCommitmentTreeFull.into())
    }
}

/// What it takes to restore the state before a block, except for the frontier
/// of the note commitment tree. See [`State::restore_frontier`].
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Undo {
    bundle_end: u64,
    effects: BlockEffects,
    next_withdrawal: u64,
    pool_value: Amount,
    /// Position in the queue for each settled withdrawal
    settled_positions: Vec<u64>,
}

#[derive(Clone)]
pub struct State {
    /// Position in the queue after the last complete bundle, which consists of
    /// all pending withdrawals before that. Those after it belong to a bundle
    /// that is still open.
    bundle_end: DatabaseUnique<UnitKey, SerdeBincode<u64>>,
    /// Effects of blocks in the active chain
    undo: DatabaseUnique<SerdeBincode<BlockHash>, SerdeBincode<Undo>>,
    /// Hashes of blocks in the active chain
    height_to_hash: DatabaseUnique<U32<BigEndian>, SerdeBincode<BlockHash>>,
    /// Position in the queue for the next withdrawal
    next_withdrawal: DatabaseUnique<UnitKey, SerdeBincode<u64>>,
    pub orchard: Orchard,
    /// Withdrawals that scruple has not paid yet, oldest first
    pending_withdrawals:
        DatabaseUnique<U64<BigEndian>, SerdeBincode<PendingWithdrawal>>,
    /// Total value of all unspent notes
    pool_value: DatabaseUnique<UnitKey, SerdeBincode<Amount>>,
    /// Block and position within the block, for transactions in the active
    /// chain
    tx_inclusions:
        DatabaseUnique<SerdeBincode<Txid>, SerdeBincode<(BlockHash, u32)>>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
}

impl State {
    pub const NUM_DBS: u32 = Orchard::NUM_DBS + 8;

    pub fn new<Tls>(env: &sneed::Env<Tls>) -> Result<Self, Error> {
        let mut rwtxn = env.write_txn()?;
        let version = DatabaseUnique::create(env, &mut rwtxn, "state_version")?;
        match version.try_get(&rwtxn, &())? {
            Some(version) if version < MIN_DB_VERSION => {
                return Err(IncompatibleVersion {
                    version,
                    db_path: env.path().to_path_buf(),
                }
                .into());
            }
            Some(_) => (),
            None => version.put(&mut rwtxn, &(), &*VERSION)?,
        }
        let res = Self {
            bundle_end: DatabaseUnique::create(env, &mut rwtxn, "bundle_end")?,
            undo: DatabaseUnique::create(env, &mut rwtxn, "undo")?,
            height_to_hash: DatabaseUnique::create(
                env,
                &mut rwtxn,
                "height_to_hash",
            )?,
            next_withdrawal: DatabaseUnique::create(
                env,
                &mut rwtxn,
                "next_withdrawal",
            )?,
            orchard: Orchard::new(env, &mut rwtxn)?,
            pending_withdrawals: DatabaseUnique::create(
                env,
                &mut rwtxn,
                "pending_withdrawals",
            )?,
            pool_value: DatabaseUnique::create(env, &mut rwtxn, "pool_value")?,
            tx_inclusions: DatabaseUnique::create(
                env,
                &mut rwtxn,
                "tx_inclusions",
            )?,
            _version: version,
        };
        rwtxn.commit()?;
        Ok(res)
    }

    /// Height and hash of the tip
    pub fn try_get_tip(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Option<(u32, BlockHash)>, Error> {
        Ok(self.height_to_hash.last(rotxn)?)
    }

    /// Hash of the active block at the specified height
    pub fn try_get_block_hash(
        &self,
        rotxn: &RoTxn,
        height: u32,
    ) -> Result<Option<BlockHash>, Error> {
        Ok(self.height_to_hash.try_get(rotxn, &height)?)
    }

    pub fn get_pool_value(&self, rotxn: &RoTxn) -> Result<Amount, Error> {
        Ok(self.pool_value.try_get(rotxn, &())?.unwrap_or(Amount::ZERO))
    }

    /// Frontier of the note commitment tree after the tip
    pub fn get_frontier(
        &self,
        rotxn: &RoTxn,
    ) -> Result<types_orchard::Frontier, Error> {
        match self.try_get_tip(rotxn)? {
            None => Ok(types_orchard::Frontier::empty()),
            Some((height, _)) => self
                .orchard
                .try_get_frontier_at(rotxn, height)?
                .ok_or(Error::NoFrontier(height)),
        }
    }

    /// Frontier of the note commitment tree after the active block at the
    /// specified height, if it was kept, which it is at multiples of
    /// [`FRONTIER_INTERVAL`]. A wallet can start there without the blocks
    /// before.
    pub fn try_get_frontier_at(
        &self,
        rotxn: &RoTxn,
        height: u32,
    ) -> Result<Option<types_orchard::Frontier>, Error> {
        self.orchard.try_get_frontier_at(rotxn, height)
    }

    /// Compute the frontier after the tip, by appending the notes of every
    /// block since the last frontier that was kept. This is needed after
    /// disconnecting blocks. `get_body` returns the bodies of active blocks.
    pub fn restore_frontier<E>(
        &self,
        rwtxn: &mut RwTxn,
        get_body: impl Fn(&RoTxn, BlockHash) -> Result<Body, E>,
    ) -> Result<(), E>
    where
        E: From<Error>,
    {
        let Some((tip, _)) = self.try_get_tip(rwtxn)? else {
            return Ok(());
        };
        if self.orchard.try_get_frontier_at(rwtxn, tip)?.is_some() {
            return Ok(());
        }
        let start = tip - tip % FRONTIER_INTERVAL;
        let mut frontier = self
            .orchard
            .try_get_frontier_at(rwtxn, start)?
            .ok_or(Error::NoFrontier(start))?;
        for height in start + 1..=tip {
            let block_hash = self
                .height_to_hash
                .get(rwtxn, &height)
                .map_err(Error::from)?;
            let undo =
                self.undo.get(rwtxn, &block_hash).map_err(Error::from)?;
            for deposit in &undo.effects.deposits {
                if let Some(note) = deposit.note() {
                    append(&mut frontier, &note.cmx())?;
                }
            }
            for bundle in get_body(rwtxn, block_hash)?.bundles() {
                for cmx in bundle.extracted_note_commitments() {
                    append(&mut frontier, cmx)?;
                }
            }
        }
        self.orchard.put_frontier(rwtxn, tip, &frontier)?;
        Ok(())
    }

    /// Withdrawals that scruple has not paid yet, oldest first
    pub fn get_pending_withdrawals(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Vec<PendingWithdrawal>, Error> {
        Ok(self
            .pending_withdrawals
            .iter(rotxn)?
            .map(|(_, withdrawal)| Ok(withdrawal))
            .collect()?)
    }

    fn get_bundle_end(&self, rotxn: &RoTxn) -> Result<u64, Error> {
        Ok(self.bundle_end.try_get(rotxn, &())?.unwrap_or(0))
    }

    /// The withdrawals that scruple should pay next, oldest first. They stay
    /// the same until scruple pays them.
    /// Empty if there are none, or if the next bundle is still open.
    pub fn get_bundle(
        &self,
        rotxn: &RoTxn,
    ) -> Result<Vec<PendingWithdrawal>, Error> {
        let bundle_end = self.get_bundle_end(rotxn)?;
        Ok(self
            .pending_withdrawals
            .iter(rotxn)?
            .take_while(|(position, _)| Ok(*position < bundle_end))
            .map(|(_, withdrawal)| Ok(withdrawal))
            .collect()?)
    }

    /// Whether a block at the specified height can add a withdrawal to an open
    /// bundle that consists of `pending`
    fn is_bundle_open(pending: &[PendingWithdrawal], height: u32) -> bool {
        pending.len() < scruple::drivechain::MAX_BUNDLE
            && pending.first().is_none_or(|first| {
                height < first.height.saturating_add(WITHDRAWAL_WINDOW)
            })
    }

    /// The withdrawals that remain pending after applying `main_blocks`, with
    /// their positions in the queue
    fn get_unpaid_withdrawals(
        &self,
        rotxn: &RoTxn,
        main_blocks: &[(MainBlockHash, MainBlock)],
    ) -> Result<Vec<(u64, PendingWithdrawal)>, Error> {
        let mut pending: Vec<(u64, PendingWithdrawal)> =
            self.pending_withdrawals.iter(rotxn)?.collect()?;
        for payout in main_blocks.iter().flat_map(|(_, block)| &block.payouts) {
            if let Some(idx) = pending
                .iter()
                .position(|(_, pending)| is_paid_by(pending, payout))
            {
                pending.remove(idx);
            }
        }
        Ok(pending)
    }

    /// Like [`Self::get_bundle`], but without the withdrawals that were paid by
    /// `main_blocks`, which are scruple blocks that no block refers to yet
    pub fn get_unpaid_bundle(
        &self,
        rotxn: &RoTxn,
        main_blocks: &[(MainBlockHash, MainBlock)],
    ) -> Result<Vec<PendingWithdrawal>, Error> {
        let bundle_end = self.get_bundle_end(rotxn)?;
        Ok(self
            .get_unpaid_withdrawals(rotxn, main_blocks)?
            .into_iter()
            .take_while(|(position, _)| *position < bundle_end)
            .map(|(_, withdrawal)| withdrawal)
            .collect())
    }

    /// The withdrawals in the open bundle, to which a block on top of the tip
    /// can add another one. `None` if it cannot.
    ///
    /// `main_blocks` are the scruple blocks that the block would apply.
    pub fn get_open_bundle(
        &self,
        rotxn: &RoTxn,
        height: u32,
        main_blocks: &[(MainBlockHash, MainBlock)],
    ) -> Result<Option<Vec<PendingWithdrawal>>, Error> {
        let bundle_end = self.get_bundle_end(rotxn)?;
        let pending = self.get_unpaid_withdrawals(rotxn, main_blocks)?;
        if pending.iter().any(|(position, _)| *position < bundle_end) {
            return Ok(None);
        }
        let pending: Vec<_> =
            pending.into_iter().map(|(_, pending)| pending).collect();
        Ok(Self::is_bundle_open(&pending, height).then_some(pending))
    }

    /// Whether the next block can include a withdrawal, unless it learns about
    /// more payouts
    pub fn accepts_withdrawals(&self, rotxn: &RoTxn) -> Result<bool, Error> {
        let height =
            self.try_get_tip(rotxn)?.map_or(0, |(height, _)| height + 1);
        Ok(self.get_open_bundle(rotxn, height, &[])?.is_some())
    }

    /// Complete the open bundle if no block after the one at the specified
    /// height can add to it
    fn update_bundle(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
    ) -> Result<(), Error> {
        if self
            .get_open_bundle(rwtxn, height.saturating_add(1), &[])?
            .is_some()
            || !self.get_bundle(rwtxn)?.is_empty()
        {
            return Ok(());
        }
        let (positions, pending): (Vec<u64>, Vec<PendingWithdrawal>) = self
            .pending_withdrawals
            .iter(rwtxn)?
            .take(scruple::drivechain::MAX_BUNDLE)
            .collect::<Vec<_>>()?
            .into_iter()
            .unzip();
        if let Some(last) = bundle::pick(&pending).checked_sub(1) {
            self.bundle_end.put(rwtxn, &(), &(positions[last] + 1))?;
        }
        Ok(())
    }

    /// Effects of a block in the active chain
    pub fn try_get_block_effects(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Option<BlockEffects>, Error> {
        Ok(self
            .undo
            .try_get(rotxn, &block_hash)?
            .map(|undo| undo.effects))
    }

    /// The block that includes a transaction, and the position within it
    pub fn try_get_tx_inclusion(
        &self,
        rotxn: &RoTxn,
        txid: Txid,
    ) -> Result<Option<(BlockHash, u32)>, Error> {
        Ok(self.tx_inclusions.try_get(rotxn, &txid)?)
    }

    /// Validate a bundle's anchor against historical roots. The proof only
    /// shows that spent notes exist relative to *some* anchor, so accepting
    /// an unknown anchor would mean accepting made-up notes.
    fn validate_anchor(
        &self,
        rotxn: &RoTxn,
        bundle: &types_orchard::Bundle<types_orchard::Authorized>,
    ) -> Result<Result<(), InvalidAnchor>, Error> {
        let anchor = *bundle.anchor();
        if anchor == types_orchard::Anchor::empty_tree() {
            if bundle.flags().spends_enabled() {
                Ok(Err(InvalidAnchor::Empty))
            } else {
                Ok(Ok(()))
            }
        } else if self
            .orchard
            .historical_roots()
            .contains_key(rotxn, &anchor)?
        {
            Ok(Ok(()))
        } else {
            Ok(Err(InvalidAnchor::Unknown(anchor)))
        }
    }

    fn validate_bundle(
        &self,
        rotxn: &RoTxn,
        bundle: &types_orchard::Bundle<types_orchard::Authorized>,
    ) -> Result<Result<(), InvalidBundle>, Error> {
        if let Err(err) = self.validate_anchor(rotxn, bundle)? {
            return Ok(Err(err.into()));
        }
        let mut nullifiers = std::collections::BTreeSet::new();
        for nullifier in bundle.nullifiers() {
            if !nullifiers.insert(nullifier)
                || self.orchard.nullifiers().contains_key(rotxn, nullifier)?
            {
                return Ok(Err(InvalidBundle::NullifierDoubleSpent(
                    *nullifier,
                )));
            }
        }
        Ok(Ok(()))
    }

    /// Check that a transaction can be included in the next block, assuming
    /// that its proof and signatures are valid.
    /// Returns the fee.
    pub fn validate_transaction(
        &self,
        rotxn: &RoTxn,
        transaction: &Transaction,
    ) -> Result<Result<Amount, InvalidTransaction>, Error> {
        let height =
            self.try_get_tip(rotxn)?.map_or(0, |(height, _)| height + 1);
        self.validate_transaction_at(rotxn, transaction, height)
    }

    /// Check that a transaction can be included in a block at `height` on
    /// top of the tip, assuming that its proof and signatures are valid.
    /// Returns the fee.
    fn validate_transaction_at(
        &self,
        rotxn: &RoTxn,
        transaction: &Transaction,
        height: u32,
    ) -> Result<Result<Amount, InvalidTransaction>, Error> {
        let Transaction {
            orchard_bundle,
            withdrawal,
            program,
            payload,
        } = transaction;
        let size = transaction.canonical_size().unwrap_or(usize::MAX);
        if size > MAX_BODY_SIZE {
            return Ok(Err(InvalidTransaction::TooLarge { size }));
        }
        let fee = match transaction.get_fee() {
            Ok(fee) => fee,
            Err(err) => return Ok(Err(err.into())),
        };
        if let Some(withdrawal) = withdrawal {
            // Scruple could never pay these
            if !withdrawal.receiver.is_supported() {
                return Ok(Err(InvalidTransaction::WithdrawalReceiver));
            }
            if withdrawal.payout < MIN_WITHDRAWAL_PAYOUT {
                return Ok(Err(InvalidTransaction::WithdrawalPayout {
                    payout: withdrawal.payout,
                }));
            }
        }
        if let Err(err) =
            program::verify(program, payload, program::Context { height })
        {
            return Ok(Err(err.into()));
        }
        if let Err(err) = self.validate_bundle(rotxn, orchard_bundle)? {
            return Ok(Err(err.into()));
        }
        Ok(Ok(fee))
    }

    fn append_bundle(
        &self,
        rwtxn: &mut RwTxn,
        frontier: &mut types_orchard::Frontier,
        bundle: &types_orchard::Bundle<types_orchard::Authorized>,
    ) -> Result<(), Error> {
        for nullifier in bundle.nullifiers() {
            self.orchard.put_nullifier(rwtxn, nullifier)?;
        }
        for cmx in bundle.extracted_note_commitments() {
            append(frontier, cmx)?;
        }
        Ok(())
    }

    /// Apply scruple blocks and a block body to the state.
    /// If this fails, `rwtxn` must be aborted.
    fn apply(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
        body: &Body,
        main_blocks: &[(MainBlockHash, MainBlock)],
    ) -> Result<(types_orchard::Frontier, Undo), Error> {
        let mut frontier = self.get_frontier(rwtxn)?;
        let mut pool_value = self.get_pool_value(rwtxn)?;
        let mut next_withdrawal =
            self.next_withdrawal.try_get(rwtxn, &())?.unwrap_or(0);
        let mut undo = Undo {
            bundle_end: self.get_bundle_end(rwtxn)?,
            effects: BlockEffects::default(),
            next_withdrawal,
            pool_value,
            settled_positions: Vec::new(),
        };
        // Scruple's deposits and payouts come first
        for (main_block_hash, main_block) in main_blocks {
            for payout in &main_block.payouts {
                let settled = self
                    .pending_withdrawals
                    .iter(rwtxn)?
                    .find(|(_, pending)| Ok(is_paid_by(pending, payout)))?;
                // It may pay a proposal that no withdrawal here asked for
                if let Some((position, withdrawal)) = settled {
                    self.pending_withdrawals.delete(rwtxn, &position)?;
                    undo.effects.settled.push(withdrawal);
                    undo.settled_positions.push(position);
                }
            }
            for (index, deposit) in (0u32..).zip(&main_block.deposits) {
                let credited = CreditedDeposit {
                    main_block: *main_block_hash,
                    index,
                    deposit: *deposit,
                };
                let Some(note) = credited.note() else {
                    continue;
                };
                append(&mut frontier, &note.cmx())?;
                pool_value = pool_value
                    .checked_add(deposit.value)
                    .ok_or(InvalidBlock::from(AmountOverflowError))?;
                undo.effects.deposits.push(credited);
            }
        }
        let Body {
            coinbase,
            transactions,
        } = body;
        if let Some(bundle) = &coinbase.orchard_bundle {
            if bundle.flags().spends_enabled() {
                return Err(InvalidBlock::CoinbaseSpends.into());
            }
            let () = self
                .validate_bundle(rwtxn, bundle)?
                .map_err(InvalidBlock::CoinbaseBundle)?;
            let () = self.append_bundle(rwtxn, &mut frontier, bundle)?;
        }
        // Payouts were applied already
        let mut open_bundle = self.get_open_bundle(rwtxn, height, &[])?;
        let mut has_withdrawal = false;
        let mut fees = Amount::ZERO;
        for transaction in transactions {
            let txid = transaction.txid();
            let fee = self
                .validate_transaction_at(rwtxn, transaction, height)?
                .map_err(|source| InvalidBlock::Transaction { txid, source })?;
            fees = fees
                .checked_add(fee)
                .ok_or(InvalidBlock::from(AmountOverflowError))?;
            // Should always succeed. If a flaw in the proof system ever let
            // someone counterfeit notes, this keeps them from withdrawing
            // more than what was deposited.
            pool_value = transaction
                .withdrawal
                .map_or(Some(fee), |withdrawal| {
                    fee.checked_add(withdrawal.payout)
                })
                .and_then(|value_balance| pool_value.checked_sub(value_balance))
                .ok_or(InvalidBlock::PoolValue)?;
            let () = self.append_bundle(
                rwtxn,
                &mut frontier,
                &transaction.orchard_bundle,
            )?;
            if let Some(withdrawal) = transaction.withdrawal {
                if std::mem::replace(&mut has_withdrawal, true) {
                    return Err(InvalidBlock::WithdrawalLimit.into());
                }
                let bundle = open_bundle
                    .take()
                    .ok_or(InvalidBlock::WithdrawalsClosed(txid))?;
                // Scruple only pays distinct outputs
                if bundle.iter().any(|other| other.withdrawal == withdrawal) {
                    return Err(InvalidBlock::WithdrawalDuplicate(txid).into());
                }
                self.pending_withdrawals.put(
                    rwtxn,
                    &next_withdrawal,
                    &PendingWithdrawal {
                        txid,
                        height,
                        withdrawal,
                    },
                )?;
                next_withdrawal += 1;
            }
        }
        let coinbase_value =
            coinbase.value().ok_or(InvalidBlock::CoinbaseNegative)?;
        if coinbase_value > fees {
            return Err(InvalidBlock::CoinbaseValue {
                value: coinbase_value,
                fees,
            }
            .into());
        }
        pool_value = pool_value
            .checked_add(coinbase_value)
            .ok_or(InvalidBlock::from(AmountOverflowError))?;
        self.next_withdrawal.put(rwtxn, &(), &next_withdrawal)?;
        self.pool_value.put(rwtxn, &(), &pool_value)?;
        self.update_bundle(rwtxn, height)?;
        Ok((frontier, undo))
    }

    /// The note commitment tree root after a block with the specified body.
    /// `rwtxn` is always aborted.
    pub fn compute_orchard_root(
        &self,
        mut rwtxn: RwTxn,
        height: u32,
        body: &Body,
        main_blocks: &[(MainBlockHash, MainBlock)],
    ) -> Result<types_orchard::Anchor, Error> {
        let (frontier, _undo) =
            self.apply(&mut rwtxn, height, body, main_blocks)?;
        drop(rwtxn);
        Ok(frontier.root().into())
    }

    /// Connect a block to the tip.
    ///
    /// `main_blocks` must be the scruple blocks after the parent's scruple
    /// reference, up to and including the block's, oldest first. Everything
    /// that does not depend on the state must have been validated already.
    ///
    /// If this fails, `rwtxn` must be aborted.
    pub fn connect_block(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
        header: &Header,
        body: &Body,
        main_blocks: &[(MainBlockHash, MainBlock)],
    ) -> Result<(), Error> {
        let tip = self.try_get_tip(rwtxn)?;
        if tip.map(|(_, hash)| hash) != header.prev_side_hash {
            return Err(Error::NotTip(
                header.prev_side_hash.unwrap_or_default().0,
            ));
        }
        let height = tip.map_or(0, |(height, _)| height + 1);
        let (frontier, undo) = self.apply(rwtxn, height, body, main_blocks)?;
        let root = frontier.root();
        if types_orchard::Anchor::from(root) != header.orchard_root {
            return Err(InvalidBlock::OrchardRoot.into());
        }
        self.orchard.put_frontier(rwtxn, height, &frontier)?;
        self.orchard.put_historical_root(rwtxn, block_hash, root)?;
        for (idx, transaction) in (0u32..).zip(&body.transactions) {
            self.tx_inclusions.put(
                rwtxn,
                &transaction.txid(),
                &(block_hash, idx),
            )?;
        }
        self.undo.put(rwtxn, &block_hash, &undo)?;
        self.height_to_hash.put(rwtxn, &height, &block_hash)?;
        Ok(())
    }

    /// Disconnect the tip. No block can be connected after that before calling
    /// [`State::restore_frontier`].
    pub fn disconnect_tip(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
        body: &Body,
    ) -> Result<(), Error> {
        let height = match self.try_get_tip(rwtxn)? {
            Some((height, tip)) if tip == block_hash => height,
            _ => return Err(Error::NotTip(block_hash.0)),
        };
        let Undo {
            bundle_end,
            effects,
            next_withdrawal,
            pool_value,
            settled_positions,
        } = self.undo.get(rwtxn, &block_hash)?;
        self.height_to_hash.delete(rwtxn, &height)?;
        self.undo.delete(rwtxn, &block_hash)?;
        for transaction in &body.transactions {
            self.tx_inclusions.delete(rwtxn, &transaction.txid())?;
        }
        for bundle in body.bundles() {
            for nullifier in bundle.nullifiers() {
                self.orchard.delete_nullifier(rwtxn, nullifier)?;
            }
        }
        self.orchard.delete_historical_root(rwtxn, block_hash)?;
        self.orchard.delete_frontier(rwtxn, height)?;
        // Withdrawals that the block added are at the end of the queue
        while let Some((position, _)) = self.pending_withdrawals.last(rwtxn)?
            && position >= next_withdrawal
        {
            self.pending_withdrawals.delete(rwtxn, &position)?;
        }
        for (position, withdrawal) in
            settled_positions.iter().zip(&effects.settled)
        {
            self.pending_withdrawals.put(rwtxn, position, withdrawal)?;
        }
        self.bundle_end.put(rwtxn, &(), &bundle_end)?;
        self.next_withdrawal.put(rwtxn, &(), &next_withdrawal)?;
        self.pool_value.put(rwtxn, &(), &pool_value)?;
        Ok(())
    }
}

impl State {
    /// Changes whenever the tip changes
    pub fn tip_watch(&self) -> tokio::sync::watch::Receiver<()> {
        self.height_to_hash.watch().clone()
    }
}

impl Watchable<()> for State {
    type WatchStream = std::pin::Pin<Box<dyn Stream<Item = ()> + Send>>;

    /// Get a signal that notifies whenever the tip changes
    fn watch(&self) -> Self::WatchStream {
        Box::pin(tokio_stream::wrappers::WatchStream::new(self.tip_watch()))
    }
}
