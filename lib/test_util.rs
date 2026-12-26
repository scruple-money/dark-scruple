//! A fake scruple node, and a chain that can do without proof of work, for tests

use std::{collections::HashMap, sync::Arc};

use parking_lot::Mutex;
use scruple::{
    chain::genesis_block,
    crypto::parse_address,
    mergemine::{
        self, MergeMineCommitment, aux_leaf, aux_root, commitment_address,
    },
    params::{Network, NetworkParams},
    pow::{RandomXEngine, genesis_randomx_seed, hash_meets_target},
    types::{
        Block as ScrupleBlock, BlockHeader, Output,
        Transaction as ScrupleTransaction,
    },
};
use serde_json::{Value, json};
use temp_dir::TempDir;

use crate::{
    chain::Chain,
    mainchain::{self, MainChain, Source},
    state::{self, InvalidBlock},
    types::{
        Amount, AuxProof, Block, BlockHash, Body, Coinbase, Deposit, Hash,
        Header, MainBlockHash, MainRef, Payout, Transaction, orchard,
    },
    wallet::Wallet,
};

pub struct TestChain {
    pub chain: Chain,
    pub scruple: FakeScruple,
    dir: TempDir,
}

/// Contents of the scruple blocks that a block refers to
#[derive(Default)]
pub struct MainEvents {
    pub deposits: Vec<Deposit>,
    pub payouts: Vec<Payout>,
}

impl MainEvents {
    /// As scruple reports them for a slot
    fn to_json(&self, slot: u8) -> Vec<Value> {
        let deposits = self.deposits.iter().map(|deposit| {
            json!({
                "kind": "deposit",
                "slot": slot,
                "dest": const_hex::encode(deposit.address.0),
                "amount": deposit.value.to_grains(),
            })
        });
        let payouts = self.payouts.iter().map(|payout| {
            json!({
                "kind": "paid",
                "slot": slot,
                "receivers": [{
                    "receiver": payout.receiver.to_string(),
                    "amount": payout.value.to_grains(),
                }],
            })
        });
        deposits.chain(payouts).collect()
    }
}

struct FakeBlocks {
    /// By hash, as `drivechain_block` returns them. Includes abandoned blocks.
    blocks: HashMap<MainBlockHash, Value>,
    /// By height
    active: Vec<MainBlockHash>,
    /// `None` while the node is stopped
    network: Option<Network>,
    /// Changes with every start
    cookie: u32,
}

impl FakeBlocks {
    fn tip(&self) -> MainRef {
        MainRef {
            height: self.active.len() as u32 - 1,
            hash: *self.active.last().unwrap(),
        }
    }

    fn push(&mut self, hash: MainBlockHash, events: Vec<Value>) -> MainRef {
        let height = self.active.len() as u64;
        let prev_hash = self.active.last().copied().unwrap_or_default();
        let block = json!({
            "height": height,
            "hash": hash.to_string(),
            "prev_hash": prev_hash.to_string(),
            "timestamp": height,
            "events": events,
        });
        self.blocks.insert(hash, block);
        self.active.push(hash);
        self.tip()
    }
}

/// A scruple node that only exists in memory. Its chain has the deposits and
/// payouts that a test puts there, and it proves work when asked to.
#[derive(Clone)]
pub struct FakeScruple {
    blocks: Arc<Mutex<FakeBlocks>>,
    engine: Arc<Mutex<RandomXEngine>>,
}

impl FakeScruple {
    const NETWORK: Network = Network::Devnet;

    /// Only has a genesis block
    pub fn new() -> Self {
        let mut blocks = FakeBlocks {
            blocks: HashMap::new(),
            active: Vec::new(),
            network: Some(Self::NETWORK),
            cookie: 0,
        };
        blocks.push(Self::genesis(Self::NETWORK), Vec::new());
        Self {
            blocks: Arc::new(Mutex::new(blocks)),
            engine: Arc::new(Mutex::new(RandomXEngine::new())),
        }
    }

    fn genesis(network: Network) -> MainBlockHash {
        let params = NetworkParams::for_network(network);
        genesis_block(&params).header.block_hash().into()
    }

    pub fn source(&self, slot: u8) -> Source {
        Source {
            rpc: Box::new(self.clone()),
            slot,
        }
    }

    pub fn main_chain(&self, slot: u8) -> MainChain {
        MainChain::new(self.source(slot), None).unwrap()
    }

    pub fn stop(&self) {
        self.blocks.lock().network = None;
    }

    /// Start again, possibly on another network
    pub fn start(&self, network: Network) {
        let mut blocks = self.blocks.lock();
        blocks.network = Some(network);
        blocks.cookie += 1;
    }

    /// Add a block with the specified drivechain events.
    /// Its timestamp is its height.
    pub fn add_block(&self, events: Vec<Value>) -> MainRef {
        let mut blocks = self.blocks.lock();
        let hash = MainBlockHash(crate::types::hash(&(
            "fake scruple block",
            blocks.blocks.len() as u64,
        )));
        blocks.push(hash, events)
    }

    /// Add a block with events of a single slot
    pub fn add_events(&self, slot: u8, events: &MainEvents) -> MainRef {
        self.add_block(events.to_json(slot))
    }

    /// Abandon all blocks after the specified height
    pub fn rewind(&self, height: u32) {
        self.blocks.lock().active.truncate(height as usize + 1);
    }

    /// The seed of every block, since tests do not get beyond the first epoch
    fn seed() -> Hash {
        genesis_randomx_seed(&NetworkParams::for_network(Self::NETWORK))
    }

    /// Create a single proof of work that commits to all of the headers.
    /// Returns the proof for each of them.
    pub fn prove(&self, chain_id: &Hash, headers: &[Header]) -> Vec<AuxProof> {
        const HEIGHT: u64 = 1;
        let miner_pk = [7; 83];
        let leaves: Vec<_> = headers
            .iter()
            .map(|header| aux_leaf(chain_id, &header.hash().0))
            .collect();
        let address = commitment_address(&miner_pk, &aux_root(&leaves));
        let transactions =
            vec![ScrupleTransaction::new_coinbase_to(HEIGHT, 2, address, 1)];
        let mut block = scruple_block(MainBlockHash::default(), transactions);
        let mut engine = self.engine.lock();
        loop {
            let hash = engine.hash_header(Self::seed(), &block.header).unwrap();
            if headers
                .iter()
                .all(|header| hash_meets_target(&hash, header.bits).unwrap())
            {
                break;
            }
            block.header.nonce += 1;
        }
        (0..leaves.len())
            .map(|idx| {
                AuxProof(mergemine::AuxProof::build(
                    &block, HEIGHT, miner_pk, &leaves, idx,
                ))
            })
            .collect()
    }

    fn block_template(&self, params: &Value) -> Value {
        let tip = self.blocks.lock().tip();
        let height = tip.height + 1;
        let (version, hash) =
            parse_address(params["address"].as_str().unwrap()).unwrap();
        let reward = Output::new(version, hash, scruple::params::BLOCK_REWARD);
        let merge_mine = &params["merge_mine"];
        let commitment = MergeMineCommitment {
            miner_pk: const_hex::decode_to_array(
                merge_mine["miner_pk"].as_str().unwrap(),
            )
            .unwrap(),
            aux_root: const_hex::decode_to_array(
                merge_mine["aux_root"].as_str().unwrap(),
            )
            .unwrap(),
            amount: merge_mine["amount"].as_u64(),
        };
        let mut coinbase = ScrupleTransaction::new_coinbase_to(
            height.into(),
            version,
            hash,
            0,
        );
        coinbase.outputs = commitment.coinbase_outputs(&reward);
        let block = scruple_block(tip.hash, vec![coinbase]);
        json!({
            "block_hex": const_hex::encode(block.to_bytes()),
            "height": height,
            "seed_hash": const_hex::encode(Self::seed()),
        })
    }

    fn try_call(&self, method: &str, params: &Value) -> Result<Value, String> {
        let block_hash = |hash: &Value| {
            MainBlockHash(
                const_hex::decode_to_array(hash.as_str().unwrap()).unwrap(),
            )
        };
        let result = match method {
            "info" => {
                let network = self.blocks.lock().network.unwrap();
                let genesis = Self::genesis(network).to_string();
                json!({ "genesis_hash": genesis })
            }
            "get_headers" => {
                let blocks = self.blocks.lock();
                let height = params["from_height"]
                    .as_u64()
                    .unwrap_or(blocks.tip().height.into());
                let headers: Vec<_> = blocks
                    .active
                    .get(height as usize)
                    .map(|hash| &blocks.blocks[hash])
                    .into_iter()
                    .collect();
                json!({ "headers": headers })
            }
            "drivechain_block" => {
                let blocks = self.blocks.lock();
                let hash = block_hash(&params["hash"]);
                if !blocks.active.contains(&hash) {
                    return Err(format!("{hash} is not in the active chain"));
                }
                blocks.blocks[&hash].clone()
            }
            "drivechain_info" => json!({ "slots": [], "owed": [] }),
            "get_block_template" => self.block_template(params),
            "submit_block" => {
                let block =
                    const_hex::decode(params["block_hex"].as_str().unwrap())
                        .unwrap();
                let block = ScrupleBlock::from_bytes(&block).unwrap();
                let mut blocks = self.blocks.lock();
                if block.header.prev_hash != blocks.tip().hash.0 {
                    return Err("not on top of the tip".to_owned());
                }
                blocks.push(block.header.block_hash().into(), Vec::new());
                json!({})
            }
            method => panic!("unexpected request: {method}"),
        };
        Ok(result)
    }
}

impl mainchain::Rpc for FakeScruple {
    fn cookie(&self) -> Result<String, mainchain::Error> {
        Ok(self.blocks.lock().cookie.to_string())
    }

    fn call(
        &self,
        cookie: &str,
        method: &'static str,
        params: Value,
    ) -> Result<Value, mainchain::Error> {
        let is_running = {
            let blocks = self.blocks.lock();
            blocks.network.is_some() && blocks.cookie.to_string() == cookie
        };
        let result = if is_running {
            self.try_call(method, &params)
        } else {
            Err("not available".to_owned())
        };
        result.map_err(|err| mainchain::Error::Rpc { method, err })
    }
}

/// Its target is very easy
fn scruple_block(
    prev_hash: MainBlockHash,
    transactions: Vec<ScrupleTransaction>,
) -> ScrupleBlock {
    ScrupleBlock {
        header: BlockHeader {
            version: 1,
            prev_hash: prev_hash.0,
            merkle_root: ScrupleBlock::compute_merkle_root(&transactions),
            timestamp: 0,
            target_bits: 0x207f_ffff,
            nonce: 0,
        },
        transactions,
    }
}

impl TestChain {
    pub fn new() -> Self {
        Self::with_scruple(&FakeScruple::new())
    }

    /// Pegged to slot 0
    pub fn with_scruple(scruple: &FakeScruple) -> Self {
        let dir = TempDir::new().unwrap();
        let env = {
            let mut options =
                heed::EnvOpenOptions::new().read_txn_without_tls();
            options.map_size(64 * 1024 * 1024).max_dbs(Chain::NUM_DBS);
            let path = dir.child("chain");
            std::fs::create_dir(&path).unwrap();
            unsafe { sneed::Env::open(&options, &path) }.unwrap()
        };
        let chain = Chain::new(env, scruple.source(0)).unwrap();
        Self {
            chain,
            scruple: scruple.clone(),
            dir,
        }
    }

    /// Create a wallet with the specified seed
    pub fn new_wallet(&self, name: &str, seed: u8) -> Wallet {
        let wallet = Wallet::new(&self.dir.child(name)).unwrap();
        wallet.set_seed(&[seed; 64]).unwrap();
        wallet
    }

    /// Create a watch-only wallet of `fvk`
    pub fn new_watch_only_wallet(
        &self,
        name: &str,
        fvk: &orchard::FullViewingKey,
    ) -> Wallet {
        let wallet = Wallet::new(&self.dir.child(name)).unwrap();
        wallet.set_full_viewing_key(fvk).unwrap();
        wallet
    }

    pub fn tip(&self) -> Option<(u32, BlockHash)> {
        let rotxn = self.chain.env().read_txn().unwrap();
        self.chain.state().try_get_tip(&rotxn).unwrap()
    }

    /// Connect a block that refers to one more scruple block than the tip
    pub fn try_mine(
        &self,
        events: MainEvents,
        coinbase: Coinbase,
        transactions: Vec<Transaction>,
    ) -> Result<BlockHash, InvalidBlock> {
        let state = self.chain.state();
        let tip = self.tip();
        let height = tip.map_or(0, |(height, _)| height + 1);
        // Scruple has to abandon the blocks that a disconnected tip refers to
        let parent_ref = tip.map_or(MainRef::default(), |(_, hash)| {
            let rotxn = self.chain.env().read_txn().unwrap();
            self.chain
                .archive()
                .get_header(&rotxn, hash)
                .unwrap()
                .main_ref
        });
        self.scruple.rewind(parent_ref.height);
        let main_chain = self.chain.main_chain();
        let main_ref = self.scruple.add_events(main_chain.slot(), &events);
        let main_block = main_chain.main_block(main_ref.hash).unwrap();
        let main_blocks = [(main_ref.hash, main_block)];
        let body = Body {
            coinbase,
            transactions,
        };
        let invalid = |err: state::Error| match err {
            state::Error::InvalidBlock(err) => err,
            err => panic!("{err:?}"),
        };
        let env = self.chain.env();
        let orchard_root = state
            .compute_orchard_root(
                env.write_txn().unwrap(),
                height,
                &body,
                &main_blocks,
            )
            .map_err(invalid)?;
        let header = Header {
            prev_side_hash: tip.map(|(_, hash)| hash),
            main_ref,
            time: main_ref.height,
            bits: 0x207f_ffff,
            merkle_root: body.compute_merkle_root(),
            orchard_root,
        };
        let block = Block {
            header,
            aux_proof: dummy_aux_proof(),
            body,
        };
        crate::types::authorization::verify_block(&block)
            .map_err(InvalidBlock::from)?;
        let mut rwtxn = env.write_txn().unwrap();
        self.chain.archive().put_block(&mut rwtxn, &block).unwrap();
        state
            .connect_block(
                &mut rwtxn,
                block.hash(),
                &block.header,
                &block.body,
                &main_blocks,
            )
            .map_err(invalid)?;
        self.chain
            .mempool()
            .connect_block(&mut rwtxn, &block.body)
            .unwrap();
        rwtxn.commit().unwrap();
        Ok(block.hash())
    }

    /// Connect empty blocks
    pub fn mine_empty(&self, count: usize) {
        for _ in 0..count {
            self.try_mine(
                MainEvents::default(),
                Coinbase::default(),
                Vec::new(),
            )
            .unwrap();
        }
    }

    pub fn disconnect_tips(&self, count: usize) {
        let mut rwtxn = self.chain.env().write_txn().unwrap();
        let state = self.chain.state();
        let archive = self.chain.archive();
        for _ in 0..count {
            let (_, tip) = state.try_get_tip(&rwtxn).unwrap().unwrap();
            let body = archive.get_body(&rwtxn, tip).unwrap();
            state.disconnect_tip(&mut rwtxn, tip, &body).unwrap();
        }
        state
            .restore_frontier(&mut rwtxn, |rotxn, hash| {
                Ok::<_, state::Error>(archive.get_body(rotxn, hash).unwrap())
            })
            .unwrap();
        rwtxn.commit().unwrap();
    }

    pub fn disconnect_tip(&self) {
        self.disconnect_tips(1);
    }

    /// Root of the note commitment tree, value of all notes, and number of
    /// pending withdrawals
    pub fn summary(&self) -> (orchard::Anchor, Amount, usize) {
        let state = self.chain.state();
        let rotxn = self.chain.env().read_txn().unwrap();
        (
            state.get_frontier(&rotxn).unwrap().root().into(),
            state.get_pool_value(&rotxn).unwrap(),
            state.get_pending_withdrawals(&rotxn).unwrap().len(),
        )
    }

    /// Create a coinbase for a block on top of the tip
    pub fn coinbase(&self, address: orchard::Address, value: u64) -> Coinbase {
        let mut rng = rand::rng();
        let mut builder = orchard::Builder::new_coinbase().unwrap();
        builder
            .add_output(address, orchard::NoteValue::from_raw(value))
            .unwrap();
        let (bundle, _) = builder.build(&mut rng).unwrap().unwrap();
        let bundle = bundle.create_proof(&mut rng).unwrap();
        let tip = self.tip();
        let sighash = Coinbase::sighash(tip.map(|(_, hash)| hash), &bundle);
        Coinbase {
            orchard_bundle: Some(
                bundle.apply_signatures(&mut rng, sighash, &[]).unwrap(),
            ),
        }
    }
}

/// Does not prove any work
pub fn dummy_aux_proof() -> AuxProof {
    AuxProof(scruple::mergemine::AuxProof {
        height: 0,
        header: BlockHeader {
            version: 0,
            prev_hash: [0; 32],
            merkle_root: [0; 32],
            timestamp: 0,
            target_bits: 0,
            nonce: 0,
        },
        coinbase: ScrupleTransaction {
            coinbase_height: None,
            inputs: Vec::new(),
            outputs: Vec::new(),
            auth: Vec::new(),
        },
        coinbase_branch: Vec::new(),
        wtxid_root: [0; 32],
        miner_pk: [0; 83],
        aux_index: 0,
        aux_branch: Vec::new(),
    })
}
