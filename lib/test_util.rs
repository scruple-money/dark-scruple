//! A chain without proof of work or a scruple node, for tests

use std::{
    collections::HashMap,
    io::{Read as _, Write as _},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::Arc,
};

use parking_lot::Mutex;
use scruple::types::{
    Block as ScrupleBlock, BlockHeader, Transaction as ScrupleTransaction,
};
use serde_json::{Value, json};
use temp_dir::TempDir;

use crate::{
    chain::Chain,
    mainchain::{self, MainChain},
    state::{self, InvalidBlock},
    types::{
        Amount, AuxProof, Block, BlockHash, Body, Coinbase, Deposit, Header,
        MainBlock, MainBlockHash, MainRef, Network, Payout, Transaction,
        orchard,
    },
    wallet::Wallet,
};

pub struct TestChain {
    pub chain: Chain,
    dir: TempDir,
}

/// Contents of the scruple blocks that a block refers to
#[derive(Default)]
pub struct MainEvents {
    pub deposits: Vec<Deposit>,
    pub payouts: Vec<Payout>,
}

/// Answers requests for scruple blocks. All of them are active.
pub struct MockScruple {
    addr: SocketAddr,
    /// Blocks and their heights, by hash
    blocks: Arc<Mutex<HashMap<String, (u64, ScrupleBlock)>>>,
}

impl MockScruple {
    pub fn new() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let blocks = Arc::new(Mutex::new(HashMap::new()));
        let _handle = std::thread::spawn({
            let blocks = blocks.clone();
            move || {
                for stream in listener.incoming() {
                    Self::respond(stream.unwrap(), &blocks.lock());
                }
            }
        });
        Self { addr, blocks }
    }

    fn respond(
        mut stream: TcpStream,
        blocks: &HashMap<String, (u64, ScrupleBlock)>,
    ) {
        let mut request = Vec::new();
        let request: Value = loop {
            let mut buf = [0; 4096];
            let len = stream.read(&mut buf).unwrap();
            assert_ne!(len, 0);
            request.extend_from_slice(&buf[..len]);
            let request = String::from_utf8_lossy(&request);
            if let Some((_, body)) = request.split_once("\r\n\r\n")
                && let Ok(request) = serde_json::from_str(body)
            {
                break request;
            }
        };
        let params = &request["params"];
        let result = match request["method"].as_str().unwrap() {
            "get_block" => blocks.get(params["hash"].as_str().unwrap()).map(
                |(height, block)| {
                    json!({
                        "height": height,
                        "raw_hex": const_hex::encode(block.to_bytes()),
                    })
                },
            ),
            "get_headers" => {
                let height = params["from_height"].as_u64().unwrap();
                let headers: Vec<_> = blocks
                    .iter()
                    .filter(|(_, (block_height, _))| *block_height == height)
                    .map(|(hash, _)| json!({ "height": height, "hash": hash }))
                    .collect();
                Some(json!({ "headers": headers }))
            }
            method => panic!("unexpected request: {method}"),
        };
        let response = match result {
            Some(result) => json!({ "ok": true, "result": result }),
            None => json!({ "ok": false, "error": "block not found" }),
        }
        .to_string();
        write!(
            stream,
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{response}",
            response.len(),
        )
        .unwrap();
    }

    /// Add a block after `parent`. Its timestamp is its height.
    pub fn add_block(
        &self,
        parent: MainRef,
        transactions: Vec<ScrupleTransaction>,
    ) -> MainRef {
        let height = parent.height + 1;
        let mut block_transactions =
            vec![ScrupleTransaction::new_coinbase(height, [1; 32], 1)];
        block_transactions.extend(transactions);
        let block = ScrupleBlock {
            header: BlockHeader {
                version: 1,
                prev_hash: parent.hash.0,
                merkle_root: ScrupleBlock::compute_merkle_root(
                    &block_transactions,
                ),
                timestamp: height,
                target_bits: 0,
                nonce: 0,
            },
            transactions: block_transactions,
        };
        let hash = block.header.block_hash();
        self.blocks
            .lock()
            .insert(const_hex::encode(hash), (height, block));
        MainRef {
            height,
            hash: hash.into(),
        }
    }
}

impl TestChain {
    /// Without a scruple node
    pub fn new() -> Self {
        Self::with_scruple_addr("127.0.0.1:1".to_owned())
    }

    pub fn with_scruple(scruple: &MockScruple) -> Self {
        Self::with_scruple_addr(scruple.addr.to_string())
    }

    fn with_scruple_addr(rpc_addr: String) -> Self {
        let dir = TempDir::new().unwrap();
        let env = {
            let mut options =
                heed::EnvOpenOptions::new().read_txn_without_tls();
            options.map_size(64 * 1024 * 1024).max_dbs(Chain::NUM_DBS);
            let path = dir.child("chain");
            std::fs::create_dir(&path).unwrap();
            unsafe { sneed::Env::open(&options, &path) }.unwrap()
        };
        std::fs::create_dir(dir.child("scruple")).unwrap();
        std::fs::write(dir.child("scruple").join(".cookie"), "cookie").unwrap();
        let main_chain = MainChain::new(mainchain::Config {
            rpc_addr,
            data_dir: dir.child("scruple"),
            network: Network::Devnet,
            slot: 0,
        });
        let chain = Chain::new(env, main_chain).unwrap();
        Self { chain, dir }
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
        let main_hash = |height: u64| {
            MainBlockHash(crate::types::hash(&("test main block", height)))
        };
        let main_height = u64::from(height) + 1;
        let main_block = MainBlock {
            height: main_height,
            prev_hash: main_hash(main_height - 1),
            timestamp: main_height,
            deposits: events.deposits,
            payouts: events.payouts,
        };
        let main_blocks = [(main_hash(main_height), main_block)];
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
            height,
            prev_side_hash: tip.map(|(_, hash)| hash),
            main_ref: MainRef {
                height: main_height,
                hash: main_hash(main_height),
            },
            time: main_height,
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

    pub fn disconnect_tip(&self) {
        let (_, tip) = self.tip().unwrap();
        let mut rwtxn = self.chain.env().write_txn().unwrap();
        let archive = self.chain.archive();
        let header = archive.get_header(&rwtxn, tip).unwrap();
        let body = archive.get_body(&rwtxn, tip).unwrap();
        self.chain
            .state()
            .disconnect_tip(&mut rwtxn, tip, &header, &body)
            .unwrap();
        rwtxn.commit().unwrap();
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
        let sighash = Coinbase::sighash(
            tip.map_or(0, |(height, _)| height + 1),
            tip.map(|(_, hash)| hash),
            &bundle,
        );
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
