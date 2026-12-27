//! Where a wallet gets its blocks from

use serde::{Deserialize, Serialize};

use crate::{
    chain::{self, Chain},
    state::CreditedDeposit,
    types::{BlockHash, Body, Transaction},
};

/// Blocks in a response stop once there are this many bytes, more or less
const MAX_BATCH_SIZE: usize = 3_000_000;

const MAX_BATCH_LEN: u32 = 1000;

/// What a wallet has to know about an active block
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WalletBlock {
    pub hash: BlockHash,
    pub prev_hash: Option<BlockHash>,
    pub body: Body,
    /// Their notes come before those of the body
    pub deposits: Vec<CreditedDeposit>,
}

/// A node, or a connection to one
pub trait Source {
    type Error: std::error::Error + Send + Sync + 'static;

    /// Hash of the active block at the specified height
    fn block_hash(&self, height: u32)
    -> Result<Option<BlockHash>, Self::Error>;

    /// Some of the active blocks that start at the specified height.
    /// Empty only if there are none.
    fn blocks(&self, from: u32) -> Result<Vec<WalletBlock>, Self::Error>;

    fn mempool(&self) -> Result<Vec<Transaction>, Self::Error>;
}

impl Source for Chain {
    type Error = chain::Error;

    fn block_hash(
        &self,
        height: u32,
    ) -> Result<Option<BlockHash>, chain::Error> {
        let rotxn = self.env().read_txn()?;
        Ok(self.state().try_get_block_hash(&rotxn, height)?)
    }

    fn blocks(&self, from: u32) -> Result<Vec<WalletBlock>, chain::Error> {
        let rotxn = self.env().read_txn()?;
        let mut blocks = Vec::new();
        let mut size = 0;
        for height in (from..).take(MAX_BATCH_LEN as usize) {
            let Some(hash) = self.state().try_get_block_hash(&rotxn, height)?
            else {
                break;
            };
            let body = self.archive().get_body(&rotxn, hash)?;
            let effects = self
                .state()
                .try_get_block_effects(&rotxn, hash)?
                .unwrap_or_default();
            size += body.canonical_size().unwrap_or(0)
                + 100 * (1 + effects.deposits.len());
            blocks.push(WalletBlock {
                hash,
                prev_hash: self
                    .archive()
                    .get_header(&rotxn, hash)?
                    .prev_side_hash,
                body,
                deposits: effects.deposits,
            });
            if size > MAX_BATCH_SIZE {
                break;
            }
        }
        Ok(blocks)
    }

    fn mempool(&self) -> Result<Vec<Transaction>, chain::Error> {
        let rotxn = self.env().read_txn()?;
        Ok(self.mempool().take_all(&rotxn)?)
    }
}
