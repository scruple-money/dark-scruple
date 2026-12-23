//! Access to scruple, the main chain, via the JSON-RPC server of a node.
//!
//! Every function here blocks, and must not be called from async code.

use std::{num::NonZeroUsize, path::PathBuf, sync::Arc};

use hashlink::LruCache;
use parking_lot::Mutex;
use scruple::{
    drivechain::{TaggedKey, auth_tagged_key, is_refund_spend},
    params::NetworkParams,
    pow::{genesis_randomx_seed, randomx_seed_height},
    types::Block as ScrupleBlock,
};
use serde_json::{Value, json};
use thiserror::Error;

use crate::types::{
    Amount, Deposit, DepositAddress, Hash, MainBlock, MainBlockHash, MainRef,
    Network, Payout, ScrupleAddress,
};

/// None of these errors imply that a block is invalid: the scruple node
/// cannot answer, or cannot answer yet.
#[derive(Clone, Debug, Error)]
pub enum Error {
    #[error("scruple block {0} is not in the active chain of the scruple node")]
    NotActive(MainBlockHash),
    #[error("scruple node: failed to read the RPC cookie: {0}")]
    Cookie(String),
    #[error("scruple node: `{method}` failed: {err}")]
    Rpc { method: &'static str, err: String },
    #[error("scruple node: unexpected response to `{method}`")]
    UnexpectedResponse { method: &'static str },
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Address (`host:port`) of the scruple node's RPC server
    pub rpc_addr: String,
    /// Data dir of the scruple node, which contains the RPC cookie
    pub data_dir: PathBuf,
    pub network: Network,
    /// The drivechain slot that this chain is pegged to
    pub slot: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct Tip {
    pub main_ref: MainRef,
    pub timestamp: u64,
}

struct Inner {
    config: Config,
    /// Deposits spend outputs of other blocks, which are often the same few
    blocks: Mutex<LruCache<MainBlockHash, Arc<ScrupleBlock>>>,
}

#[derive(Clone)]
#[repr(transparent)]
pub struct MainChain(Arc<Inner>);

fn parse_hash(value: &Value) -> Option<Hash> {
    const_hex::decode_to_array(value.as_str()?).ok()
}

impl MainChain {
    const BLOCK_CACHE_SIZE: NonZeroUsize = NonZeroUsize::new(64).unwrap();

    pub fn new(config: Config) -> Self {
        Self(Arc::new(Inner {
            config,
            blocks: Mutex::new(LruCache::new(Self::BLOCK_CACHE_SIZE.get())),
        }))
    }

    pub fn network(&self) -> Network {
        self.0.config.network
    }

    pub fn slot(&self) -> u8 {
        self.0.config.slot
    }

    pub fn call(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, Error> {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
        let Config {
            rpc_addr, data_dir, ..
        } = &self.0.config;
        // The cookie changes whenever the scruple node restarts
        let cookie =
            scruple::rpc::read_rpc_cookie(data_dir).map_err(Error::Cookie)?;
        scruple::rpc::call_rpc_with_timeout(
            rpc_addr,
            method,
            params,
            Some(&cookie),
            Some(TIMEOUT),
        )
        .map_err(|err| Error::Rpc { method, err })
    }

    pub fn tip(&self) -> Result<Tip, Error> {
        const METHOD: &str = "get_headers";
        let resp = self.call(METHOD, json!({ "count": 1 }))?;
        let header = &resp["headers"][0];
        let tip = || {
            Some(Tip {
                main_ref: MainRef {
                    height: header["height"].as_u64()?,
                    hash: parse_hash(&header["hash"])?.into(),
                },
                timestamp: header["timestamp"].as_u64()?,
            })
        };
        tip().ok_or(Error::UnexpectedResponse { method: METHOD })
    }

    /// The active block at the specified height, if there is one
    pub fn active_hash(
        &self,
        height: u64,
    ) -> Result<Option<MainBlockHash>, Error> {
        const METHOD: &str = "get_headers";
        let resp =
            self.call(METHOD, json!({ "from_height": height, "count": 1 }))?;
        let headers = resp["headers"]
            .as_array()
            .ok_or(Error::UnexpectedResponse { method: METHOD })?;
        let Some(header) = headers.first() else {
            return Ok(None);
        };
        if header["height"].as_u64() != Some(height) {
            return Err(Error::UnexpectedResponse { method: METHOD });
        }
        parse_hash(&header["hash"])
            .map(|hash| Some(hash.into()))
            .ok_or(Error::UnexpectedResponse { method: METHOD })
    }

    pub fn is_active(&self, main_ref: MainRef) -> Result<bool, Error> {
        Ok(self.active_hash(main_ref.height)? == Some(main_ref.hash))
    }

    /// The RandomX seed for scruple blocks at the specified height.
    /// `None` if the scruple node does not have the block that determines it.
    pub fn randomx_seed(&self, height: u64) -> Result<Option<Hash>, Error> {
        match randomx_seed_height(height) {
            None => Ok(Some(genesis_randomx_seed(
                &NetworkParams::for_network(self.network().into()),
            ))),
            Some(seed_height) => {
                Ok(self.active_hash(seed_height)?.map(|hash| hash.0))
            }
        }
    }

    fn block_with_height(
        &self,
        hash: MainBlockHash,
    ) -> Result<(u64, Arc<ScrupleBlock>), Error> {
        const METHOD: &str = "get_block";
        const UNEXPECTED: Error = Error::UnexpectedResponse { method: METHOD };
        let resp = self.call(METHOD, json!({ "hash": hash.to_string() }))?;
        let height = resp["height"].as_u64().ok_or(UNEXPECTED)?;
        let raw = resp["raw_hex"]
            .as_str()
            .and_then(|raw| const_hex::decode(raw).ok())
            .ok_or(UNEXPECTED)?;
        let block = ScrupleBlock::from_bytes(&raw).map_err(|_| UNEXPECTED)?;
        let block = Arc::new(block);
        self.0.blocks.lock().insert(hash, block.clone());
        Ok((height, block))
    }

    fn block(&self, hash: MainBlockHash) -> Result<Arc<ScrupleBlock>, Error> {
        let cached = self.0.blocks.lock().get(&hash).cloned();
        match cached {
            Some(block) => Ok(block),
            None => Ok(self.block_with_height(hash)?.1),
        }
    }

    /// Read everything that matters to this chain from a scruple block.
    /// The block must be in the scruple node's active chain.
    pub fn main_block(&self, hash: MainBlockHash) -> Result<MainBlock, Error> {
        const UNEXPECTED: Error = Error::UnexpectedResponse {
            method: "get_block",
        };
        let (height, block) = self.block_with_height(hash)?;
        let mut deposits = Vec::new();
        let mut payouts = Vec::new();
        for tx in block.transactions.iter().skip(1) {
            let mut spends_state = false;
            for auth in &tx.auth {
                let Some(output) = auth_tagged_key(auth) else {
                    continue;
                };
                // A refund takes a tagged output back, so that it never
                // reached the treasury
                if is_refund_spend(auth) {
                    continue;
                }
                match output.keys() {
                    [TaggedKey::Deposit { slot, dest }]
                        if *slot == self.slot() =>
                    {
                        for outpoint in &tx.inputs {
                            let spent_block = self
                                .active_hash(outpoint.height)?
                                .ok_or(Error::NotActive(hash))?;
                            let spent_block = self.block(spent_block)?;
                            let spent = spent_block
                                .transactions
                                .get(outpoint.tx_index as usize)
                                .and_then(|tx| {
                                    tx.outputs.get(outpoint.out_index as usize)
                                })
                                .ok_or(UNEXPECTED)?;
                            if spent.addr_hash == output.address() {
                                deposits.push(Deposit {
                                    address: DepositAddress(*dest),
                                    value: Amount::from_grains(spent.amount),
                                });
                            }
                        }
                    }
                    [TaggedKey::State { .. }] => spends_state = true,
                    _ => (),
                }
            }
            // The key that spends the treasury is public, so anyone can create
            // a transaction that looks like the treasury's, in the same block.
            // It must not hide the payouts of the real one. Its own outputs do
            // no harm, since they really pay the receivers. Count them once,
            // no matter how many such outputs the transaction spends.
            if spends_state {
                payouts.extend(tx.outputs.iter().map(|output| Payout {
                    receiver: ScrupleAddress {
                        version: output.addr_version,
                        hash: output.addr_hash,
                    },
                    value: Amount::from_grains(output.amount),
                }));
            }
        }
        // The spent outputs were looked up by height, so the result is only
        // correct if the block was active all along. It would otherwise be
        // stored, and break consensus with other nodes.
        if !self.is_active(MainRef { height, hash })? {
            return Err(Error::NotActive(hash));
        }
        Ok(MainBlock {
            height,
            prev_hash: block.header.prev_hash.into(),
            timestamp: block.header.timestamp,
            deposits,
            payouts,
        })
    }

    /// State of every drivechain slot, as reported by scruple
    pub fn drivechain_info(&self) -> Result<Value, Error> {
        self.call("drivechain_info", json!({}))
    }

    /// The scruple address that deposits to `address`.
    /// `refund_key` can take the deposit back until it is swept.
    pub fn deposit_output(
        &self,
        address: DepositAddress,
        refund_key: Option<&str>,
    ) -> Result<Value, Error> {
        let mut params = json!({
            "slot": self.slot(),
            "dest": address.to_string(),
        });
        if let Some(refund_key) = refund_key {
            params["refund_key"] = refund_key.into();
        }
        self.call("drivechain_deposit", params)
    }

    pub fn format_address(&self, address: &ScrupleAddress) -> String {
        address.format_for_network(self.network().into())
    }
}

#[cfg(test)]
mod tests {
    use scruple::{
        crypto::sign_message,
        drivechain::{TaggedKey, treasury_key},
        types::{OutPoint, Output, Transaction, TxAuth},
    };

    use super::*;
    use crate::test_util::{MockScruple, TestChain};

    /// A transaction that spends `1-of-2 {K, DC_S}` outputs, as the treasury
    /// transaction does
    fn state_tx(states: &[u8], receiver: u8, amount: u64) -> Transaction {
        let (treasury_pk, treasury_sk) = treasury_key();
        let auth = states.iter().map(|state| {
            let state = TaggedKey::State {
                state_hash: [*state; 32],
            };
            let mut pubkeys = vec![*treasury_pk, state.to_key()];
            pubkeys.sort();
            let signer = pubkeys.iter().position(|key| key == treasury_pk);
            let sig = sign_message(treasury_sk, &[0; 32]).unwrap();
            TxAuth::multisig(1, pubkeys, vec![(signer.unwrap() as u8, sig)])
        });
        Transaction {
            coinbase_height: None,
            inputs: vec![OutPoint {
                height: 0,
                tx_index: 0,
                out_index: 0,
            }],
            outputs: vec![Output::new(1, [receiver; 32], amount)],
            auth: auth.collect(),
        }
    }

    /// Anyone can create a transaction that looks like the treasury's. If it
    /// hid the payouts of the real one, then the withdrawals would stay
    /// pending, and be paid again.
    #[test]
    fn fake_treasury_tx_does_not_hide_payouts() {
        let scruple = MockScruple::new();
        let test = TestChain::with_scruple(&scruple);
        let real = state_tx(&[1], 5, 50_000);
        let fake = state_tx(&[2, 3], 6, 7_000);
        let main_ref = scruple.add_block(MainRef::default(), vec![real, fake]);
        let main_block =
            test.chain.main_chain().main_block(main_ref.hash).unwrap();
        let payout = |receiver, value| Payout {
            receiver: ScrupleAddress {
                version: 1,
                hash: [receiver; 32],
            },
            value: Amount::from_grains(value),
        };
        // The outputs of the fake one are real payments, but only once each
        assert_eq!(main_block.payouts, [payout(5, 50_000), payout(6, 7_000)]);
    }
}
