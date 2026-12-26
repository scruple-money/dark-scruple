//! Orchard state

use heed::{
    byteorder::BigEndian,
    types::{SerdeBincode, U32, Unit},
};
use sneed::{DatabaseUnique, RoDatabaseUnique, RoTxn, RwTxn};

use crate::{
    state::Error,
    types::{
        BlockHash,
        orchard::{Anchor, Frontier, MerkleHashOrchard, Nullifier},
    },
};

/// The frontiers after blocks at multiples of this height are kept. The others
/// can be computed from them, and wallets can start there.
pub const FRONTIER_INTERVAL: u32 = 1_000;

#[derive(Clone)]
pub struct Orchard {
    /// Maps block hashes to historical roots.
    /// A value for `None` MUST always exist.
    block_hash_to_root:
        DatabaseUnique<SerdeBincode<Option<BlockHash>>, SerdeBincode<Anchor>>,
    /// Frontiers of the note commitment tree after active blocks, by height:
    /// after the tip, and at multiples of [`FRONTIER_INTERVAL`]
    frontiers: DatabaseUnique<U32<BigEndian>, SerdeBincode<Frontier>>,
    /// Maps historical roots to block hashes.
    /// At least one value must always exist, which maps to `None`.
    historical_roots:
        DatabaseUnique<SerdeBincode<Anchor>, SerdeBincode<Option<BlockHash>>>,
    nullifiers: DatabaseUnique<SerdeBincode<Nullifier>, Unit>,
}

impl Orchard {
    pub const NUM_DBS: u32 = 4;

    pub fn new<Tls>(
        env: &sneed::Env<Tls>,
        rwtxn: &mut RwTxn,
    ) -> Result<Self, Error> {
        let block_hash_to_root =
            DatabaseUnique::create(env, rwtxn, "orchard_block_hash_to_root")?;
        let frontiers =
            DatabaseUnique::create(env, rwtxn, "orchard_frontiers")?;
        let historical_roots =
            DatabaseUnique::create(env, rwtxn, "orchard_historical_roots")?;
        let nullifiers =
            DatabaseUnique::create(env, rwtxn, "orchard_nullifiers")?;
        let res = Self {
            block_hash_to_root,
            frontiers,
            historical_roots,
            nullifiers,
        };
        if res.historical_roots.len(rwtxn)? == 0 {
            let empty_root = Frontier::empty().root().into();
            res.block_hash_to_root.put(rwtxn, &None, &empty_root)?;
            res.historical_roots.put(rwtxn, &empty_root, &None)?;
        }
        assert_ne!(res.block_hash_to_root.len(rwtxn)?, 0);
        Ok(res)
    }

    /// The frontier after the active block at the specified height, if it was
    /// kept
    pub(in crate::state) fn try_get_frontier_at(
        &self,
        rotxn: &RoTxn,
        height: u32,
    ) -> Result<Option<Frontier>, Error> {
        Ok(self.frontiers.try_get(rotxn, &height)?)
    }

    pub fn historical_roots(
        &self,
    ) -> &RoDatabaseUnique<SerdeBincode<Anchor>, SerdeBincode<Option<BlockHash>>>
    {
        &self.historical_roots
    }

    pub fn nullifiers(
        &self,
    ) -> &RoDatabaseUnique<SerdeBincode<Nullifier>, Unit> {
        &self.nullifiers
    }

    /// Store the frontier after a new tip
    pub(in crate::state) fn put_frontier(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
        frontier: &Frontier,
    ) -> Result<(), Error> {
        self.frontiers.put(rwtxn, &height, frontier)?;
        if let Some(parent) = height.checked_sub(1)
            && !parent.is_multiple_of(FRONTIER_INTERVAL)
        {
            self.frontiers.delete(rwtxn, &parent)?;
        }
        Ok(())
    }

    /// Delete the frontier after a disconnected block, if it is there
    pub(in crate::state) fn delete_frontier(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
    ) -> Result<(), Error> {
        self.frontiers.delete(rwtxn, &height)?;
        Ok(())
    }

    /// Store a historical root, if it is new.
    /// Returns `true` if the root is new, `false` otherwise
    pub(in crate::state) fn put_historical_root(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
        root: MerkleHashOrchard,
    ) -> Result<bool, Error> {
        let root = Anchor::from(root);
        if self.historical_roots.contains_key(rwtxn, &root)? {
            Ok(false)
        } else {
            self.block_hash_to_root
                .put(rwtxn, &Some(block_hash), &root)?;
            self.historical_roots.put(rwtxn, &root, &Some(block_hash))?;
            Ok(true)
        }
    }

    pub(in crate::state) fn put_nullifier(
        &self,
        rwtxn: &mut RwTxn,
        nullifier: &Nullifier,
    ) -> Result<(), Error> {
        self.nullifiers
            .put(rwtxn, nullifier, &())
            .map_err(Error::from)
    }

    /// Delete the historical root for the specified block hash
    pub(in crate::state) fn delete_historical_root(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
    ) -> Result<bool, Error> {
        let Some(root) =
            self.block_hash_to_root.try_get(rwtxn, &Some(block_hash))?
        else {
            return Ok(false);
        };
        self.block_hash_to_root.delete(rwtxn, &Some(block_hash))?;
        self.historical_roots.delete(rwtxn, &root)?;
        Ok(true)
    }

    pub(in crate::state) fn delete_nullifier(
        &self,
        rwtxn: &mut RwTxn,
        nullifier: &Nullifier,
    ) -> Result<bool, Error> {
        self.nullifiers
            .delete(rwtxn, nullifier)
            .map_err(Error::from)
    }
}
