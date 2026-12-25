//! Access to scruple, the main chain, via the JSON-RPC server of a node.
//!
//! Every function here blocks, and must not be called from async code.

use std::{path::PathBuf, sync::Arc};

use scruple::{
    drivechain_history::SlotBlock,
    params::NetworkParams,
    pow::{genesis_randomx_seed, randomx_seed_height},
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

#[derive(Clone)]
#[repr(transparent)]
pub struct MainChain(Arc<Config>);

fn parse_hash(value: &Value) -> Option<Hash> {
    const_hex::decode_to_array(value.as_str()?).ok()
}

impl MainChain {
    pub fn new(config: Config) -> Self {
        Self(Arc::new(config))
    }

    pub fn network(&self) -> Network {
        self.0.network
    }

    pub fn slot(&self) -> u8 {
        self.0.slot
    }

    pub fn call(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, Error> {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
        let Config {
            rpc_addr, data_dir, ..
        } = &*self.0;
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

    /// Read everything that matters to this chain from a scruple block.
    /// The block must be in the scruple node's active chain.
    ///
    /// This comes from scruple's own drivechain history. The treasury
    /// transaction pays the withdrawals of every slot without saying which is
    /// whose, and also bonds, so its outputs alone cannot tell the ones of this
    /// chain apart from identical ones.
    pub fn main_block(&self, hash: MainBlockHash) -> Result<MainBlock, Error> {
        const METHOD: &str = "drivechain_block";
        let resp = self.call(METHOD, json!({ "hash": hash.to_string() }))?;
        let block = SlotBlock::from_json(&resp, self.slot())
            .filter(|block| block.hash == hash.0)
            .ok_or(Error::UnexpectedResponse { method: METHOD })?;
        let deposits =
            block.deposits.into_iter().map(|(dest, value)| Deposit {
                address: DepositAddress(dest),
                value: Amount::from_grains(value),
            });
        let payouts = block.payouts.into_iter().map(|output| Payout {
            receiver: ScrupleAddress {
                version: output.addr_version,
                hash: output.addr_hash,
            },
            value: Amount::from_grains(output.amount),
        });
        Ok(MainBlock {
            height: block.height,
            prev_hash: block.prev_hash.into(),
            timestamp: block.timestamp,
            deposits: deposits.collect(),
            payouts: payouts.collect(),
        })
    }

    /// State of every drivechain slot, as reported by scruple
    pub fn drivechain_info(&self) -> Result<Value, Error> {
        self.call("drivechain_info", json!({}))
    }

    /// The scruple address that deposits to `address`.
    /// `refund_key` can take the deposit back until scruple includes it.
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
    use super::*;
    use crate::test_util::{MockScruple, TestChain};

    /// If the payout of another slot, or a bond, counted as one of this chain,
    /// then an identical withdrawal here would never be paid.
    #[test]
    fn only_events_of_this_slot_count() {
        let scruple = MockScruple::new();
        // Pegged to slot 0
        let test = TestChain::with_scruple(&scruple);
        let receiver = ScrupleAddress {
            version: 1,
            hash: [5; 32],
        };
        let address = receiver.format_for_network(Network::Devnet.into());
        let paid = |slot: u8, value: u64| {
            json!({
                "kind": "paid",
                "slot": slot,
                "receivers": [{ "receiver": address, "amount": value }],
                "bond": { "receiver": address, "amount": 100_000 },
            })
        };
        let deposit = |slot: u8, value: u64| {
            json!({
                "kind": "deposit",
                "slot": slot,
                "dest": const_hex::encode([slot; 32]),
                "amount": value,
            })
        };
        let main_ref = scruple.add_block(
            MainRef::default(),
            vec![
                paid(3, 50_000),
                paid(0, 7_000),
                deposit(3, 1),
                deposit(0, 2),
            ],
        );
        let main_block =
            test.chain.main_chain().main_block(main_ref.hash).unwrap();
        assert_eq!(
            main_block.payouts,
            [Payout {
                receiver,
                value: Amount::from_grains(7_000),
            }]
        );
        assert_eq!(
            main_block.deposits,
            [Deposit {
                address: DepositAddress([0; 32]),
                value: Amount::from_grains(2),
            }]
        );
        assert_eq!((main_block.height, main_block.timestamp), (1, 1));

        let unknown = MainBlockHash([9; 32]);
        assert!(test.chain.main_chain().main_block(unknown).is_err());
    }
}
