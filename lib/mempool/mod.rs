use std::collections::BTreeSet;

use fallible_iterator::FallibleIterator as _;
use futures::Stream;
use heed::types::SerdeBincode;
use sneed::{DatabaseUnique, RoTxn, RwTxn, UnitKey};

use crate::{
    db::{IncompatibleVersion, MIN_DB_VERSION},
    types::{
        Amount, Body, Transaction, Txid, VERSION, Version, orchard::Nullifier,
        program,
    },
    util::Watchable,
};

pub mod error;
pub use error::{Error, Rejected};

/// Largest program that is relayed, the size of
/// [`htlc`](crate::types::program::htlc):
/// `SHA256 PUSH 32 <hash> EQUAL PUSH 4 <height> MIN_HEIGHT OR`
pub const MAX_STANDARD_PROGRAM_SIZE: usize = 44;
/// Most payload items that are relayed: a preimage
pub const MAX_STANDARD_PAYLOAD_ITEMS: usize = 1;
/// Largest payload item that is relayed: a 32-byte preimage
pub const MAX_STANDARD_PAYLOAD_ITEM_SIZE: usize = 32;

/// Transactions that pay less (in grains per 1000 bytes) are not relayed
pub const MIN_RELAY_FEE_PER_KB: u64 = 100;

/// The smallest fee for a transaction of the specified size, rounded up
pub fn min_relay_fee(size: usize) -> Amount {
    let fee = (size as u64).saturating_mul(MIN_RELAY_FEE_PER_KB);
    Amount::from_grains(fee.div_ceil(1000))
}

fn fee_and_size(transaction: &Transaction) -> (Amount, usize) {
    (
        transaction.get_fee().unwrap_or(Amount::ZERO),
        transaction.canonical_size().unwrap_or(usize::MAX),
    )
}

#[derive(Clone)]
pub struct MemPool {
    transactions: DatabaseUnique<SerdeBincode<Txid>, SerdeBincode<Transaction>>,
    used_nullifiers:
        DatabaseUnique<SerdeBincode<Nullifier>, SerdeBincode<Txid>>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
}

impl MemPool {
    pub const NUM_DBS: u32 = 3;

    pub fn new<Tls>(env: &sneed::Env<Tls>) -> Result<Self, Error> {
        let mut rwtxn = env.write_txn()?;
        let version =
            DatabaseUnique::create(env, &mut rwtxn, "mempool_version")?;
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
        };
        let transactions =
            DatabaseUnique::create(env, &mut rwtxn, "transactions")?;
        let used_nullifiers =
            DatabaseUnique::create(env, &mut rwtxn, "used_nullifiers")?;
        rwtxn.commit()?;
        Ok(Self {
            transactions,
            used_nullifiers,
            _version: version,
        })
    }

    /// Check that a transaction pays enough to be relayed, and to replace the
    /// transactions that spend the same notes. Returns the latter.
    ///
    /// This accepts what miners prefer. While blocks cannot include
    /// withdrawals, any other transaction is worth more to the next miner. It
    /// must not be replaced by a withdrawal in turn, or else alternating
    /// between the two would be free.
    pub fn check_policy(
        &self,
        rotxn: &RoTxn,
        transaction: &Transaction,
        accepts_withdrawals: bool,
    ) -> Result<Result<BTreeSet<Txid>, Rejected>, Error> {
        let (fee, size) = fee_and_size(transaction);
        let minimum = min_relay_fee(size);
        if fee < minimum {
            return Ok(Err(Rejected::MinRelayFee { fee, minimum }));
        }
        // Consensus accepts these, so that a soft fork can give them a
        // meaning. Until then, nobody should rely on them.
        if program::uses_unassigned_opcode(&transaction.program) != Some(false)
        {
            return Ok(Err(Rejected::ReservedOpcode));
        }
        // Consensus allows more. These limits can be lifted later.
        if transaction.program.len() > MAX_STANDARD_PROGRAM_SIZE {
            return Ok(Err(Rejected::ProgramSize {
                size: transaction.program.len(),
            }));
        }
        if transaction.payload.len() > MAX_STANDARD_PAYLOAD_ITEMS
            || transaction
                .payload
                .iter()
                .any(|item| item.len() > MAX_STANDARD_PAYLOAD_ITEM_SIZE)
        {
            return Ok(Err(Rejected::PayloadSize));
        }
        let mut conflicts = BTreeSet::new();
        for nullifier in transaction.orchard_bundle.nullifiers() {
            conflicts.extend(self.used_nullifiers.try_get(rotxn, nullifier)?);
        }
        // Total of the fees that must be exceeded
        let mut conflicting = None;
        for txid in &conflicts {
            let other = self.transactions.get(rotxn, txid)?;
            let (other_fee, other_size) = fee_and_size(&other);
            match (&other.withdrawal, &transaction.withdrawal) {
                (Some(_), None) if !accepts_withdrawals => continue,
                (None, Some(_)) if !accepts_withdrawals => {
                    return Ok(Err(Rejected::WithdrawalsClosed {
                        conflicts_with: *txid,
                    }));
                }
                (None, None) => {
                    let rate = |fee: Amount, other_size: usize| {
                        u128::from(fee.to_grains()) * other_size as u128
                    };
                    if rate(fee, other_size) <= rate(other_fee, size) {
                        return Ok(Err(Rejected::ReplacementFeeRate {
                            conflicts_with: *txid,
                        }));
                    }
                }
                _ => (),
            }
            let total = conflicting.unwrap_or(Amount::ZERO);
            conflicting = Some(
                total
                    .checked_add(other_fee)
                    .unwrap_or(Amount::from_grains(u64::MAX)),
            );
        }
        if let Some(conflicting) = conflicting
            && fee <= conflicting
        {
            return Ok(Err(Rejected::ReplacementFee { fee, conflicting }));
        }
        Ok(Ok(conflicts))
    }

    /// Add a transaction that was validated against the current state,
    /// replacing those that it conflicts with.
    /// Returns `false` if it was already present.
    pub fn insert(
        &self,
        rwtxn: &mut RwTxn,
        transaction: &Transaction,
        accepts_withdrawals: bool,
    ) -> Result<Result<bool, Rejected>, Error> {
        let txid = transaction.txid();
        if self.transactions.contains_key(rwtxn, &txid)? {
            return Ok(Ok(false));
        }
        let conflicts =
            match self.check_policy(rwtxn, transaction, accepts_withdrawals)? {
                Ok(conflicts) => conflicts,
                Err(err) => return Ok(Err(err)),
            };
        for replaced in conflicts {
            self.delete(rwtxn, replaced)?;
            tracing::debug!(%replaced, by = %txid, "replaced transaction");
        }
        for nullifier in transaction.orchard_bundle.nullifiers() {
            self.used_nullifiers.put(rwtxn, nullifier, &txid)?;
        }
        self.transactions.put(rwtxn, &txid, transaction)?;
        tracing::debug!(%txid, "added transaction to mempool");
        Ok(Ok(true))
    }

    /// Returns `true` if the transaction existed
    pub fn delete(&self, rwtxn: &mut RwTxn, txid: Txid) -> Result<bool, Error> {
        let Some(transaction) = self.transactions.try_get(rwtxn, &txid)? else {
            return Ok(false);
        };
        for nullifier in transaction.orchard_bundle.nullifiers() {
            self.used_nullifiers.delete(rwtxn, nullifier)?;
        }
        self.transactions.delete(rwtxn, &txid)?;
        Ok(true)
    }

    pub fn contains(&self, rotxn: &RoTxn, txid: Txid) -> Result<bool, Error> {
        Ok(self.transactions.contains_key(rotxn, &txid)?)
    }

    pub fn try_get(
        &self,
        rotxn: &RoTxn,
        txid: Txid,
    ) -> Result<Option<Transaction>, Error> {
        Ok(self.transactions.try_get(rotxn, &txid)?)
    }

    pub fn take_all(&self, rotxn: &RoTxn) -> Result<Vec<Transaction>, Error> {
        Ok(self
            .transactions
            .iter(rotxn)?
            .map(|(_, transaction)| Ok(transaction))
            .collect()?)
    }

    /// Delete the transactions of a block, and those that conflict with them.
    pub fn connect_block(
        &self,
        rwtxn: &mut RwTxn,
        body: &Body,
    ) -> Result<(), Error> {
        for transaction in &body.transactions {
            for nullifier in transaction.orchard_bundle.nullifiers() {
                if let Some(txid) =
                    self.used_nullifiers.try_get(rwtxn, nullifier)?
                {
                    self.delete(rwtxn, txid)?;
                }
            }
        }
        Ok(())
    }
}

impl Watchable<()> for MemPool {
    type WatchStream = std::pin::Pin<Box<dyn Stream<Item = ()> + Send>>;

    /// Get a signal that notifies whenever the mempool changes
    fn watch(&self) -> Self::WatchStream {
        Box::pin(tokio_stream::wrappers::WatchStream::new(
            self.transactions.watch().clone(),
        ))
    }
}
