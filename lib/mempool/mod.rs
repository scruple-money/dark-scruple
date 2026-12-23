use fallible_iterator::FallibleIterator as _;
use futures::Stream;
use heed::types::SerdeBincode;
use sneed::{DatabaseUnique, RoTxn, RwTxn, UnitKey};

use crate::{
    db::{IncompatibleVersion, MIN_DB_VERSION},
    types::{Body, Transaction, Txid, VERSION, Version, orchard::Nullifier},
    util::Watchable,
};

pub mod error;
pub use error::{Error, NullifierDoubleSpent};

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

    /// Add a transaction that was validated against the current state.
    /// Returns `false` if it was already present.
    pub fn insert(
        &self,
        rwtxn: &mut RwTxn,
        transaction: &Transaction,
    ) -> Result<Result<bool, NullifierDoubleSpent>, Error> {
        let txid = transaction.txid();
        if self.transactions.contains_key(rwtxn, &txid)? {
            return Ok(Ok(false));
        }
        for nullifier in transaction.orchard_bundle.nullifiers() {
            if let Some(conflicts_with) =
                self.used_nullifiers.try_get(rwtxn, nullifier)?
            {
                return Ok(Err(NullifierDoubleSpent { conflicts_with }));
            }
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
