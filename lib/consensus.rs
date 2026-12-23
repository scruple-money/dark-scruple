//! Proof of work.
//!
//! The chain is merge-mined with scruple: a block is backed by a scruple
//! header whose coinbase commits to the block hash, and whose RandomX hash
//! meets the block's own target. The header does not have to end up in the
//! scruple chain.

use scruple::{
    params::{LWMA_WINDOW, NetworkParams},
    pow::{
        PowError, SharedVerifier, hash_meets_target, next_target_bits,
        work_from_bits,
    },
    types::BlockHeader,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::types::{AuxProof, Hash, HeaderHash, Network};

pub const TARGET_BLOCK_TIME_SECS: u64 = 600;

/// Target of the first block
const INITIAL_TARGET_BITS: u32 = 0x2003_ffff;

/// Easiest target
const MAX_TARGET_BITS: u32 = 0x207f_ffff;

/// Number of ancestors that determine the target of a block
pub const TARGET_WINDOW: usize = LWMA_WINDOW + 1;

/// Maximum size of a block body, in its canonical encoding
pub const MAX_BODY_SIZE: usize = 8 * 1024 * 1024;

/// Number of blocks that can add a withdrawal to a bundle, starting with the
/// block that adds the first one. Each block can add at most one. The bundle
/// is complete after these blocks, or earlier if it is full, and there cannot
/// be more withdrawals until scruple pays it.
pub const WITHDRAWAL_WINDOW: u32 = 15;

/// Accumulated work, in big-endian byte order, so that the byte order is also
/// the numeric order.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    Deserialize,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
)]
#[repr(transparent)]
#[serde(transparent)]
pub struct Work(Hash);

impl Work {
    /// Work after adding a block with the specified target
    pub fn add_block(self, bits: u32) -> Result<Self, PowError> {
        let total = scruple::pow::U256::from_be_bytes(&self.0)
            .saturating_add(work_from_bits(bits)?);
        Ok(Self(total.to_be_bytes()))
    }
}

impl std::fmt::Display for Work {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hex = const_hex::encode(self.0);
        write!(f, "0x{:0>1}", hex.trim_start_matches('0'))
    }
}

/// Identifies this chain in a merge-mining commitment.
/// Chains on different networks or slots must not share work.
pub fn chain_id(network: Network, slot: u8) -> Hash {
    const DOMAIN: &str = "dark-scruple-chain-id-v1";
    let network: &[u8] = match network {
        Network::Devnet => b"devnet",
        Network::Mainnet => b"mainnet",
        Network::Testnet => b"testnet",
    };
    let data = borsh::to_vec(&(network, slot))
        .expect("serializing to a vec does not fail");
    blake3::derive_key(DOMAIN, &data)
}

/// The target of the block that comes after `window`, which are the times and
/// targets of up to [`TARGET_WINDOW`] ancestors, oldest first.
pub fn next_bits(window: &[(u64, u32)]) -> u32 {
    let params = NetworkParams {
        target_block_time_secs: TARGET_BLOCK_TIME_SECS,
        initial_target_bits: INITIAL_TARGET_BITS,
        max_target_bits: MAX_TARGET_BITS,
        ..NetworkParams::for_network(scruple::params::Network::Devnet)
    };
    let headers: Vec<_> = window
        .iter()
        .map(|&(timestamp, target_bits)| BlockHeader {
            version: 0,
            prev_hash: [0; 32],
            merkle_root: [0; 32],
            timestamp,
            target_bits,
            nonce: 0,
        })
        .collect();
    next_target_bits(&params, &headers)
}

#[derive(Debug, Error)]
pub enum VerifyPowError {
    #[error("invalid merge-mining commitment: {0}")]
    Commitment(String),
    #[error("insufficient proof of work")]
    InsufficientWork,
    #[error("proof of work error: {0}")]
    Pow(PowError),
}

/// Verify that an auxiliary proof backs a block with the specified target.
///
/// `seed` must be the RandomX seed of the scruple block height that the proof
/// claims.
pub fn verify_pow(
    verifier: &SharedVerifier,
    chain_id: &Hash,
    header_hash: HeaderHash,
    bits: u32,
    aux_proof: &AuxProof,
    seed: Hash,
) -> Result<(), VerifyPowError> {
    let AuxProof(aux_proof) = aux_proof;
    // Much cheaper than computing a RandomX hash
    let () = aux_proof
        .verify_commitment(chain_id, &header_hash.0)
        .map_err(VerifyPowError::Commitment)?;
    let pow_hash = verifier
        .hash_header(seed, &aux_proof.header)
        .map_err(VerifyPowError::Pow)?;
    if hash_meets_target(&pow_hash, bits).map_err(VerifyPowError::Pow)? {
        Ok(())
    } else {
        Err(VerifyPowError::InsufficientWork)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chain_ids_are_distinct() {
        let mut ids = std::collections::HashSet::new();
        for network in [Network::Devnet, Network::Mainnet, Network::Testnet] {
            for slot in 0..scruple::drivechain::SLOTS as u8 {
                assert!(ids.insert(chain_id(network, slot)));
            }
        }
    }

    #[test]
    fn work_accumulates_and_orders() {
        let easy = Work::default().add_block(MAX_TARGET_BITS).unwrap();
        let hard = Work::default().add_block(INITIAL_TARGET_BITS).unwrap();
        assert!(Work::default() < easy);
        assert!(easy < hard);
        assert!(hard < hard.add_block(MAX_TARGET_BITS).unwrap());
    }

    #[test]
    fn target_follows_block_times() {
        assert_eq!(next_bits(&[]), INITIAL_TARGET_BITS);
        let next = |spacing: u64| {
            let window: Vec<_> = (0..TARGET_WINDOW as u64)
                .map(|idx| (1_000_000 + idx * spacing, 0x1f00_ffff))
                .collect();
            let bits = next_bits(&window);
            Work::default().add_block(bits).unwrap()
        };
        assert!(
            next(TARGET_BLOCK_TIME_SECS / 2) > next(TARGET_BLOCK_TIME_SECS)
        );
        assert!(
            next(TARGET_BLOCK_TIME_SECS) > next(TARGET_BLOCK_TIME_SECS * 2)
        );
    }
}
