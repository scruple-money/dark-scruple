//! Access to scruple, the main chain, via the JSON-RPC server of a node.
//!
//! Every function here blocks, and must not be called from async code.

use std::{path::PathBuf, sync::Arc};

use scruple::{
    drivechain_history::SlotBlock,
    params::{Network, NetworkParams},
    pow::{genesis_randomx_seed, randomx_seed_height},
};
use serde::Deserialize as _;
use serde_json::{Value, json};
use thiserror::Error;

use crate::types::{
    Amount, Deposit, DepositAddress, Hash, MainBlock, MainBlockHash, MainRef,
    Payout, ScrupleAddress,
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
    #[error("scruple node: unknown network {0}")]
    UnknownNetwork(Value),
}

#[derive(Clone, Debug)]
pub struct Config {
    /// Address (`host:port`) of the scruple node's RPC server
    pub rpc_addr: String,
    /// Data dir of the scruple node, which contains the RPC cookie
    pub data_dir: PathBuf,
    /// The drivechain slot that this chain is pegged to
    pub slot: u8,
}

#[derive(Clone, Copy, Debug)]
pub struct Tip {
    pub main_ref: MainRef,
    pub timestamp: u64,
}

/// Answers the requests of a [`MainChain`]
pub trait Rpc: Send + Sync {
    fn call(&self, method: &'static str, params: Value)
    -> Result<Value, Error>;
}

/// The RPC server of a scruple node
struct NodeRpc {
    addr: String,
    data_dir: PathBuf,
}

impl Rpc for NodeRpc {
    fn call(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, Error> {
        const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);
        // The cookie changes whenever the scruple node restarts
        let cookie = scruple::rpc::read_rpc_cookie(&self.data_dir)
            .map_err(Error::Cookie)?;
        scruple::rpc::call_rpc_with_timeout(
            &self.addr,
            method,
            params,
            Some(&cookie),
            Some(TIMEOUT),
        )
        .map_err(|err| Error::Rpc { method, err })
    }
}

struct Inner {
    rpc: Box<dyn Rpc>,
    /// Of the network that the scruple node reports
    params: NetworkParams,
    slot: u8,
}

#[derive(Clone)]
#[repr(transparent)]
pub struct MainChain(Arc<Inner>);

fn parse_hash(value: &Value) -> Option<Hash> {
    const_hex::decode_to_array(value.as_str()?).ok()
}

impl MainChain {
    /// Fails if the scruple node is not available, since everything else
    /// depends on which chain it follows
    pub fn connect(config: Config) -> Result<Self, Error> {
        let Config {
            rpc_addr,
            data_dir,
            slot,
        } = config;
        let rpc = NodeRpc {
            addr: rpc_addr,
            data_dir,
        };
        Self::new(rpc, slot)
    }

    pub fn new<R>(rpc: R, slot: u8) -> Result<Self, Error>
    where
        R: Rpc + 'static,
    {
        let network = rpc.call("info", json!({}))?["network"].take();
        let network = Network::deserialize(&network)
            .map_err(|_| Error::UnknownNetwork(network))?;
        Ok(Self(Arc::new(Inner {
            rpc: Box::new(rpc),
            params: NetworkParams::for_network(network),
            slot,
        })))
    }

    /// Name of the network that the scruple node is part of
    pub fn network(&self) -> &'static str {
        self.0.params.network.as_str()
    }

    pub fn slot(&self) -> u8 {
        self.0.slot
    }

    pub fn call(
        &self,
        method: &'static str,
        params: Value,
    ) -> Result<Value, Error> {
        self.0.rpc.call(method, params)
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
            None => Ok(Some(genesis_randomx_seed(&self.0.params))),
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
        address.format_for_network(self.0.params.network)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_util::FakeScruple;

    /// If the payout of another slot, or a bond, counted as one of this chain,
    /// then an identical withdrawal here would never be paid.
    #[test]
    fn only_events_of_this_slot_count() {
        let scruple = FakeScruple::new();
        let main_chain = scruple.main_chain(0);
        let receiver = ScrupleAddress {
            version: 1,
            hash: [5; 32],
        };
        let address = main_chain.format_address(&receiver);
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
        let main_ref = scruple.add_block(vec![
            paid(3, 50_000),
            paid(0, 7_000),
            deposit(3, 1),
            deposit(0, 2),
        ]);
        let main_block = main_chain.main_block(main_ref.hash).unwrap();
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
        assert!(main_chain.main_block(unknown).is_err());
    }

    /// The chain is on whichever network the scruple node reports
    #[test]
    fn network_comes_from_scruple() {
        struct Info(Value);

        impl Rpc for Info {
            fn call(
                &self,
                method: &'static str,
                _params: Value,
            ) -> Result<Value, Error> {
                assert_eq!(method, "info");
                Ok(self.0.clone())
            }
        }

        let address = ScrupleAddress {
            version: 1,
            hash: [5; 32],
        };
        let mut addresses = std::collections::HashSet::new();
        for network in ["mainnet", "testnet", "devnet"] {
            let info = Info(json!({ "network": network }));
            let main_chain = MainChain::new(info, 0).unwrap();
            assert_eq!(main_chain.network(), network);
            assert!(addresses.insert(main_chain.format_address(&address)));
        }
        for info in [json!({ "network": "other" }), json!({}), json!(null)] {
            assert!(matches!(
                MainChain::new(Info(info), 0),
                Err(Error::UnknownNetwork(_))
            ));
        }
    }
}
