//! Every block that has been validated as far as possible without knowing the
//! state that it builds on, whether or not it is in the active chain.

use fallible_iterator::FallibleIterator as _;
use heed::types::{SerdeBincode, Unit};
use serde::{Deserialize, Serialize};
use sneed::{DatabaseUnique, RoTxn, RwTxn, UnitKey};

use crate::{
    consensus::{self, Work},
    db::{IncompatibleVersion, MIN_DB_VERSION},
    types::{
        AuxProof, Block, BlockHash, Body, Header, MainBlock, MainBlockHash,
        VERSION, Version,
    },
};

pub mod error;
pub use error::Error;

/// What can be computed from a header and its ancestors, without which it would
/// take all of them to find out
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
struct Position {
    height: u32,
    /// Work of the block and all of its ancestors
    total_work: Work,
}

#[derive(Clone)]
pub struct Archive {
    aux_proofs: DatabaseUnique<SerdeBincode<BlockHash>, SerdeBincode<AuxProof>>,
    bodies: DatabaseUnique<SerdeBincode<BlockHash>, SerdeBincode<Body>>,
    /// The ancestors of a header are always present.
    /// Blocks that are known to be invalid are not present.
    headers: DatabaseUnique<SerdeBincode<BlockHash>, SerdeBincode<Header>>,
    invalid_blocks: DatabaseUnique<SerdeBincode<BlockHash>, Unit>,
    /// Blocks without successors
    leaves: DatabaseUnique<SerdeBincode<BlockHash>, Unit>,
    main_blocks:
        DatabaseUnique<SerdeBincode<MainBlockHash>, SerdeBincode<MainBlock>>,
    positions: DatabaseUnique<SerdeBincode<BlockHash>, SerdeBincode<Position>>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
}

impl Archive {
    pub const NUM_DBS: u32 = 8;

    pub fn new<Tls>(env: &sneed::Env<Tls>) -> Result<Self, Error> {
        let mut rwtxn = env.write_txn()?;
        let version =
            DatabaseUnique::create(env, &mut rwtxn, "archive_version")?;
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
            aux_proofs: DatabaseUnique::create(env, &mut rwtxn, "aux_proofs")?,
            bodies: DatabaseUnique::create(env, &mut rwtxn, "bodies")?,
            headers: DatabaseUnique::create(env, &mut rwtxn, "headers")?,
            invalid_blocks: DatabaseUnique::create(
                env,
                &mut rwtxn,
                "invalid_blocks",
            )?,
            leaves: DatabaseUnique::create(env, &mut rwtxn, "leaves")?,
            main_blocks: DatabaseUnique::create(
                env,
                &mut rwtxn,
                "main_blocks",
            )?,
            positions: DatabaseUnique::create(env, &mut rwtxn, "positions")?,
            _version: version,
        };
        rwtxn.commit()?;
        Ok(res)
    }

    pub fn try_get_header(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Option<Header>, Error> {
        Ok(self.headers.try_get(rotxn, &block_hash)?)
    }

    pub fn get_header(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Header, Error> {
        self.try_get_header(rotxn, block_hash)?
            .ok_or(Error::NoHeader(block_hash))
    }

    pub fn contains(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<bool, Error> {
        Ok(self.headers.contains_key(rotxn, &block_hash)?)
    }

    pub fn try_get_body(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Option<Body>, Error> {
        Ok(self.bodies.try_get(rotxn, &block_hash)?)
    }

    pub fn get_body(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Body, Error> {
        self.try_get_body(rotxn, block_hash)?
            .ok_or(Error::NoBody(block_hash))
    }

    pub fn try_get_block(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Option<Block>, Error> {
        let Some(header) = self.try_get_header(rotxn, block_hash)? else {
            return Ok(None);
        };
        Ok(Some(Block {
            header,
            aux_proof: self.aux_proofs.get(rotxn, &block_hash)?,
            body: self.get_body(rotxn, block_hash)?,
        }))
    }

    /// Total work up to and including the specified block
    pub fn get_total_work(
        &self,
        rotxn: &RoTxn,
        block_hash: Option<BlockHash>,
    ) -> Result<Work, Error> {
        match block_hash {
            None => Ok(Work::default()),
            Some(block_hash) => self
                .positions
                .try_get(rotxn, &block_hash)?
                .map(|position| position.total_work)
                .ok_or(Error::NoHeader(block_hash)),
        }
    }

    /// Height of a block, whether or not it is active. `None` if it is
    /// unknown.
    pub fn try_get_height(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<Option<u32>, Error> {
        Ok(self
            .positions
            .try_get(rotxn, &block_hash)?
            .map(|position| position.height))
    }

    pub fn get_height(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<u32, Error> {
        self.try_get_height(rotxn, block_hash)?
            .ok_or(Error::NoHeader(block_hash))
    }

    pub fn is_invalid(
        &self,
        rotxn: &RoTxn,
        block_hash: BlockHash,
    ) -> Result<bool, Error> {
        Ok(self.invalid_blocks.contains_key(rotxn, &block_hash)?)
    }

    /// Every block without successors
    pub fn leaves(&self, rotxn: &RoTxn) -> Result<Vec<BlockHash>, Error> {
        Ok(self.leaves.iter_keys(rotxn)?.collect()?)
    }

    /// The time that a successor of the specified block must exceed.
    /// `None` if there is no such block.
    pub fn median_time_past(
        &self,
        rotxn: &RoTxn,
        parent: Option<BlockHash>,
    ) -> Result<Option<u64>, Error> {
        let mut times = Vec::with_capacity(consensus::MEDIAN_TIME_WINDOW);
        let mut cursor = parent;
        while let Some(block_hash) = cursor
            && times.len() < consensus::MEDIAN_TIME_WINDOW
        {
            let header = self.get_header(rotxn, block_hash)?;
            times.push(u64::from(header.time));
            cursor = header.prev_side_hash;
        }
        Ok(consensus::median_time_past(times))
    }

    /// The target that a successor of the specified block must have
    pub fn next_bits(
        &self,
        rotxn: &RoTxn,
        parent: Option<BlockHash>,
    ) -> Result<u32, Error> {
        let mut window = Vec::with_capacity(consensus::TARGET_WINDOW);
        let mut cursor = parent;
        while let Some(block_hash) = cursor
            && window.len() < consensus::TARGET_WINDOW
        {
            let header = self.get_header(rotxn, block_hash)?;
            window.push((u64::from(header.time), header.bits));
            cursor = header.prev_side_hash;
        }
        window.reverse();
        Ok(consensus::next_bits(&window))
    }

    /// Store a block. The parent must exist already.
    pub fn put_block(
        &self,
        rwtxn: &mut RwTxn,
        block: &Block,
    ) -> Result<(), Error> {
        let Block {
            header,
            aux_proof,
            body,
        } = block;
        let block_hash = block.hash();
        if self.contains(rwtxn, block_hash)? {
            return Ok(());
        }
        let height = match header.prev_side_hash {
            None => 0,
            Some(parent) => self.get_height(rwtxn, parent)? + 1,
        };
        let total_work = self
            .get_total_work(rwtxn, header.prev_side_hash)?
            .add_block(header.bits)
            .map_err(|_| Error::InvalidTarget(block_hash))?;
        self.headers.put(rwtxn, &block_hash, header)?;
        self.aux_proofs.put(rwtxn, &block_hash, aux_proof)?;
        self.bodies.put(rwtxn, &block_hash, body)?;
        let position = Position { height, total_work };
        self.positions.put(rwtxn, &block_hash, &position)?;
        if let Some(parent) = &header.prev_side_hash {
            self.leaves.delete(rwtxn, parent)?;
        }
        self.leaves.put(rwtxn, &block_hash, &())?;
        Ok(())
    }

    /// Mark a block as invalid without storing it
    pub fn put_invalid(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
    ) -> Result<(), Error> {
        Ok(self.invalid_blocks.put(rwtxn, &block_hash, &())?)
    }

    /// Delete a block and all of its descendants, and mark them as invalid.
    /// None of them may be in the active chain.
    pub fn invalidate_block(
        &self,
        rwtxn: &mut RwTxn,
        block_hash: BlockHash,
    ) -> Result<(), Error> {
        let Some(header) = self.try_get_header(rwtxn, block_hash)? else {
            return self.put_invalid(rwtxn, block_hash);
        };
        let height = self.get_height(rwtxn, block_hash)?;
        // Every descendant is an ancestor of a leaf
        let mut invalid = std::collections::HashSet::from([block_hash]);
        for leaf in self.leaves(rwtxn)? {
            let mut branch = Vec::new();
            let mut cursor = Some(leaf);
            while let Some(hash) = cursor
                && hash != block_hash
            {
                if self.get_height(rwtxn, hash)? <= height {
                    branch.clear();
                    break;
                }
                branch.push(hash);
                cursor = self.get_header(rwtxn, hash)?.prev_side_hash;
            }
            invalid.extend(branch);
        }
        for block_hash in &invalid {
            self.headers.delete(rwtxn, block_hash)?;
            self.aux_proofs.delete(rwtxn, block_hash)?;
            self.bodies.delete(rwtxn, block_hash)?;
            self.positions.delete(rwtxn, block_hash)?;
            self.leaves.delete(rwtxn, block_hash)?;
            self.put_invalid(rwtxn, *block_hash)?;
        }
        // The parent is a leaf, if it has no other successors
        if let Some(parent) = header.prev_side_hash {
            let has_successor = self
                .headers
                .iter(rwtxn)?
                .any(|(_, header)| Ok(header.prev_side_hash == Some(parent)))?;
            if !has_successor {
                self.leaves.put(rwtxn, &parent, &())?;
            }
        }
        Ok(())
    }

    pub fn try_get_main_block(
        &self,
        rotxn: &RoTxn,
        main_block_hash: MainBlockHash,
    ) -> Result<Option<MainBlock>, Error> {
        Ok(self.main_blocks.try_get(rotxn, &main_block_hash)?)
    }

    pub fn put_main_block(
        &self,
        rwtxn: &mut RwTxn,
        main_block_hash: MainBlockHash,
        main_block: &MainBlock,
    ) -> Result<(), Error> {
        Ok(self.main_blocks.put(rwtxn, &main_block_hash, main_block)?)
    }
}
