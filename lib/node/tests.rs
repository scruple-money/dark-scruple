//! Several nodes that are connected to each other, and follow the same scruple
//! chain

use std::{
    collections::HashSet,
    net::{Ipv4Addr, SocketAddr, UdpSocket},
    time::{Duration, Instant},
};

use orchard::note::ExtractedNoteCommitment;
use temp_dir::TempDir;

use super::{Config, FatalErrorTx, Node};
use crate::{
    block_builder::BlockBuilder,
    consensus::WITHDRAWAL_WINDOW,
    test_util::{FakeScruple, MainEvents},
    types::{
        Amount, BlockHash, Deposit, Payout, Transaction, Withdrawal,
        light::{self, CompactBlock, CompactTx, TreeState, path},
        orchard::Frontier,
    },
    util::unix_time,
    wallet::{Payment, Wallet},
};

const SLOT: u8 = 1;
const FEE: u64 = 10_000;

struct TestNode {
    node: Node,
    wallet: Wallet,
    builder: BlockBuilder,
    addr: SocketAddr,
    /// Time of the last block. Blocks pretend to be slow, and therefore have to
    /// be in the past, so that the difficulty stays low.
    time: u64,
    _dir: TempDir,
}

struct Network {
    scruple: FakeScruple,
    runtime: tokio::runtime::Runtime,
    fatal_error_tx: FatalErrorTx,
    fatal_error_rx: futures::channel::mpsc::UnboundedReceiver<super::TaskError>,
}

impl Network {
    fn new() -> Self {
        let (fatal_error_tx, fatal_error_rx) =
            futures::channel::mpsc::unbounded();
        Self {
            scruple: FakeScruple::new(),
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap(),
            fatal_error_tx,
            fatal_error_rx,
        }
    }

    fn start(&self, seed: u8, peer: Option<&TestNode>) -> TestNode {
        const MONTH: u64 = 30 * 24 * 60 * 60;
        let dir = TempDir::new().unwrap();
        let addr = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|socket| socket.local_addr())
            .unwrap();
        let config = Config {
            datadir: dir.child("node"),
            bind_addr: addr,
            main_chain: self.scruple.source(SLOT),
            add_peers: peer.map(|peer| peer.addr.into()).into_iter().collect(),
            server_names: HashSet::new(),
        };
        let node = {
            let _guard = self.runtime.enter();
            Node::new(config, &self.runtime, self.fatal_error_tx.clone())
                .unwrap()
        };
        let wallet = Wallet::new(&dir.child("wallet")).unwrap();
        wallet.set_seed(&[seed; 64]).unwrap();
        TestNode {
            builder: BlockBuilder::new(
                node.chain().clone(),
                wallet.get_internal_address().unwrap(),
            ),
            node,
            wallet,
            addr,
            time: unix_time() - MONTH,
            _dir: dir,
        }
    }

    /// Mine a block with everything in the mempool, and prove its work
    fn mine(&self, node: &mut TestNode) -> BlockHash {
        node.time += 600;
        let chain = node.node.chain();
        let mut candidate = chain.get_candidate(0).unwrap();
        candidate.time = node.time;
        let template = node.builder.complete(candidate).unwrap();
        let aux_proof = self
            .scruple
            .prove(chain.chain_id(), std::slice::from_ref(&template.header))
            .remove(0);
        let block = template.into_block(aux_proof);
        assert!(chain.store_block(&block).unwrap());
        assert!(chain.activate_best_chain().unwrap());
        assert_eq!(node.tip(), Some(block.hash()));
        block.hash()
    }
}

impl TestNode {
    fn tip(&self) -> Option<BlockHash> {
        self.node.try_get_best_hash().unwrap()
    }

    /// Total balance
    fn balance(&self) -> u64 {
        self.wallet.sync(self.node.chain()).unwrap();
        self.wallet.get_balance().unwrap().total.to_grains()
    }

    /// Value of all notes, and number of pending withdrawals
    fn state(&self) -> (u64, usize) {
        let chain = self.node.chain();
        let rotxn = chain.env().read_txn().unwrap();
        (
            chain.state().get_pool_value(&rotxn).unwrap().to_grains(),
            chain.state().get_pending_withdrawals(&rotxn).unwrap().len(),
        )
    }

    fn send(
        &self,
        payment: Option<Payment>,
        withdrawal: Option<Withdrawal>,
    ) -> Transaction {
        self.wallet.sync(self.node.chain()).unwrap();
        let fee = Amount::from_grains(FEE);
        let transaction = self
            .wallet
            .create_transaction(rand::rng(), payment, withdrawal, fee)
            .unwrap();
        self.node.submit_transaction(&transaction).unwrap();
        transaction
    }

    fn deposit(&self, value: u64) -> MainEvents {
        MainEvents {
            deposits: vec![Deposit {
                address: self.wallet.get_new_deposit_address().unwrap(),
                value: Amount::from_grains(value),
            }],
            payouts: Vec::new(),
        }
    }
}

#[track_caller]
fn wait_for(what: &str, condition: impl Fn() -> bool) {
    const TIMEOUT: Duration = Duration::from_secs(60);
    let start = Instant::now();
    while !condition() {
        assert!(start.elapsed() < TIMEOUT, "timed out: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn nodes_agree_from_deposit_to_payout() {
    let network = Network::new();
    let scruple = &network.scruple;
    let mut alice = network.start(1, None);
    let bob = network.start(2, Some(&alice));
    let agree = |nodes: &[&TestNode]| {
        wait_for("nodes agree", || {
            nodes.iter().all(|node| node.tip() == nodes[0].tip())
        });
    };

    // Deposit. That of another slot is not ours.
    scruple.add_events(SLOT + 1, &alice.deposit(5_000));
    scruple.add_events(SLOT, &alice.deposit(100_000));
    network.mine(&mut alice);
    agree(&[&alice, &bob]);
    assert_eq!((alice.balance(), bob.state()), (100_000, (100_000, 0)));

    // Private payment. Alice mines it, so she gets her fee back.
    let payment = Payment {
        address: bob.wallet.get_new_address().unwrap(),
        value: Amount::from_grains(50_000),
    };
    alice.send(Some(payment), None);
    network.mine(&mut alice);
    agree(&[&alice, &bob]);
    assert_eq!((alice.balance(), bob.balance()), (50_000, 50_000));

    // Bob withdraws, and alice learns about it from him
    agree(&[&alice, &bob]);
    let withdrawal = Withdrawal {
        receiver: format!("xsl1:{}", "01".repeat(32)).parse().unwrap(),
        payout: Amount::from_grains(20_000),
    };
    let txid = bob.send(None, Some(withdrawal)).txid();
    wait_for("alice knows the withdrawal", || {
        let chain = alice.node.chain();
        let rotxn = chain.env().read_txn().unwrap();
        chain.mempool().try_get(&rotxn, txid).unwrap().is_some()
    });
    network.mine(&mut alice);
    agree(&[&alice, &bob]);
    assert_eq!(alice.state(), (80_000, 1));
    assert_eq!(bob.state(), (80_000, 1));

    // Miners vote for the bundle once it is complete
    assert_eq!(alice.builder.vote().unwrap()["vote"], "abstain");
    for _ in 1..WITHDRAWAL_WINDOW {
        network.mine(&mut alice);
    }
    assert_eq!(alice.builder.vote().unwrap()["vote"], "up");
    let payout = MainEvents {
        deposits: Vec::new(),
        payouts: vec![Payout {
            receiver: withdrawal.receiver,
            value: withdrawal.payout,
        }],
    };
    scruple.add_events(SLOT + 1, &payout);
    network.mine(&mut alice);
    assert_eq!(alice.state(), (80_000, 1));
    // That was the payout of another slot
    assert_eq!(alice.builder.vote().unwrap()["vote"], "up");
    scruple.add_events(SLOT, &payout);
    // Do not pay it again, although no block refers to the payout yet
    assert_eq!(alice.builder.vote().unwrap()["vote"], "abstain");
    assert_eq!(alice.state(), (80_000, 1));
    network.mine(&mut alice);
    agree(&[&alice, &bob]);
    assert_eq!(alice.state(), (80_000, 0));
    assert_eq!(bob.state(), (80_000, 0));
    assert_eq!(bob.balance(), 20_000);

    // Another node syncs from scratch, with bob's seed
    let carol = network.start(2, Some(&alice));
    agree(&[&alice, &bob, &carol]);
    assert_eq!(carol.balance(), 20_000);

    // Alice abandons the last block, and mines a better branch
    let abandoned = alice.tip().unwrap();
    alice.node.chain().invalidate_block(abandoned).unwrap();
    assert_eq!(alice.state(), (80_000, 1));
    network.mine(&mut alice);
    network.mine(&mut alice);
    agree(&[&alice, &bob, &carol]);
    assert_eq!(bob.state(), (80_000, 0));

    // Scruple abandons a block with a deposit. The nodes notice on their own.
    let height = scruple.add_block(Vec::new()).height;
    network.mine(&mut alice);
    let before = alice.tip();
    scruple.add_events(SLOT, &bob.deposit(7_000));
    network.mine(&mut alice);
    agree(&[&alice, &bob, &carol]);
    assert_eq!(carol.state(), (87_000, 0));
    scruple.rewind(height);
    scruple.add_block(Vec::new());
    for node in [&alice, &bob, &carol] {
        wait_for("deposit is gone", || node.tip() == before);
        assert_eq!(node.state(), (80_000, 0));
    }
    network.mine(&mut alice);
    agree(&[&alice, &bob, &carol]);
    assert_eq!((carol.balance(), carol.state()), (20_000, (80_000, 0)));
}

/// The owner of the process exits when a task fails
#[test]
fn node_stops_if_scruple_is_on_another_chain() {
    let mut network = Network::new();
    let mut node = network.start(1, None);
    network.mine(&mut node);
    let tip = node.tip();
    network.scruple.stop();
    // Longer than it takes to notice
    std::thread::sleep(Duration::from_secs(3));
    assert!(network.fatal_error_rx.try_recv().is_err());
    network.scruple.start(scruple::params::Network::Testnet);
    let err = network
        .runtime
        .block_on(async {
            let next = futures::StreamExt::next(&mut network.fatal_error_rx);
            tokio::time::timeout(Duration::from_secs(30), next).await
        })
        .unwrap()
        .unwrap();
    assert!(err.err.contains("another chain"), "{err}");
    assert_eq!(node.tip(), tip);
}

/// A light wallet can pay, and follow the chain, with what a node serves
#[test]
fn light_wallets_are_served() {
    let network = Network::new();
    let mut alice = network.start(1, None);
    let listener = network
        .runtime
        .block_on(tokio::net::TcpListener::bind("localhost:0"))
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = network
        .runtime
        .spawn(crate::wallet_server::run(alice.node.clone(), listener));
    let get = |path: &str| {
        let mut body = Vec::new();
        let response = ureq::get(&format!("{url}{path}")).call().unwrap();
        std::io::Read::read_to_end(&mut response.into_reader(), &mut body)
            .unwrap();
        body
    };
    let status = |after: Option<u64>| {
        let after =
            after.map_or(String::new(), |after| format!("?after={after}"));
        let body = get(&format!("{}{after}", path::STATUS));
        serde_json::from_slice::<light::Status>(&body).unwrap()
    };

    let info: light::Info = serde_json::from_slice(&get(path::INFO)).unwrap();
    assert_eq!(info.api_version, light::API_VERSION);
    let chain_id = const_hex::encode(alice.node.chain().chain_id());
    assert_eq!((info.chain_id, info.slot), (chain_id, SLOT));
    assert_eq!(status(None).tip, None);

    network.scruple.add_events(SLOT, &alice.deposit(100_000));
    network.mine(&mut alice);
    assert_eq!(status(None).tip.unwrap().hash, alice.tip().unwrap());
    let tree = get(&format!("{}?height=5", path::TREE));
    assert!(light::decode::<Option<TreeState>>(&tree).unwrap().is_none());

    // Pay
    assert_eq!(alice.balance(), 100_000);
    let transaction = alice
        .wallet
        .create_transaction(rand::rng(), None, None, Amount::from_grains(FEE))
        .unwrap();
    let submit = |body: &[u8]| {
        let url = format!("{url}{}", path::SUBMIT);
        match ureq::post(&url).send_bytes(body) {
            Ok(response) => response.status(),
            Err(ureq::Error::Status(status, _)) => status,
            Err(err) => panic!("{err}"),
        }
    };
    assert_eq!(submit(&[1, 2]), 400);
    // The server may still be counting the last block
    let mut seen = status(None);
    assert_eq!(submit(&light::encode(&transaction)), 200);
    wait_for("the payment is served", || {
        let mempool = get(path::MEMPOOL);
        let mempool: Vec<CompactTx> = light::decode(&mempool).unwrap();
        mempool.iter().any(|tx| tx.txid == transaction.txid())
    });
    // Waiting for a change ends when there is one
    let start = Instant::now();
    seen = status(Some(seen.revision));
    assert!(start.elapsed() < Duration::from_secs(25));
    network.mine(&mut alice);
    while seen.tip.unwrap().hash != alice.tip().unwrap() {
        seen = status(Some(seen.revision));
    }

    // The blocks are a chain with everything that belongs to the tree
    let blocks = get(&format!("{}?from=0&limit=1000", path::BLOCKS));
    let blocks: Vec<CompactBlock> = light::decode(&blocks).unwrap();
    let mut frontier = Frontier::empty();
    let mut parent = None;
    for block in &blocks {
        assert_eq!(block.prev_hash, parent);
        parent = Some(block.hash);
        let actions = block.transactions.iter().flat_map(|tx| &tx.actions);
        let actions = block.coinbase.iter().chain(actions);
        let cmxs = actions.map(|action| action.parse().unwrap().cmx());
        for pegged in &block.pegged {
            let cmx = ExtractedNoteCommitment::from_bytes(pegged).unwrap();
            assert!(frontier.append(&cmx.into()));
        }
        for cmx in cmxs {
            assert!(frontier.append(&cmx.into()));
        }
        assert_eq!(block.orchard_root, frontier.root().into());
    }
    assert_eq!(parent, alice.tip());
    let last = blocks.last().unwrap();
    assert_eq!(last.height as usize + 1, blocks.len());
    assert_eq!(last.transactions[0].txid, transaction.txid());
    assert_eq!(last.transactions[0].fee, Amount::from_grains(FEE));
    assert!(!last.coinbase.is_empty() && !blocks[0].pegged.is_empty());
    server.abort();
}

#[test]
fn explorer_follows_the_chain() {
    let network = Network::new();
    let mut alice = network.start(1, None);
    let listener = network
        .runtime
        .block_on(tokio::net::TcpListener::bind("localhost:0"))
        .unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = network
        .runtime
        .spawn(crate::explorer::run(alice.node.clone(), listener));
    let get = |path: &str| {
        ureq::get(&format!("{url}{path}"))
            .call()
            .map(|response| response.into_string().unwrap())
            .map_err(|err| err.into_response().unwrap().status())
    };
    assert!(get("/").unwrap().contains("no blocks yet"));
    assert_eq!(get("/block/0"), Err(404));

    let updates = ureq::get(&format!("{url}/updates"))
        .timeout(Duration::from_secs(60))
        .call()
        .unwrap();
    let mut updates =
        std::io::BufRead::lines(std::io::BufReader::new(updates.into_reader()));
    let mut wait_for_update = |text: &str| {
        let is_found = updates.any(|line| {
            let line = line.unwrap();
            line.starts_with("data: elements <main id=\"live\">")
                && line.contains(text)
        });
        assert!(is_found);
    };
    wait_for_update("no blocks yet");
    network.scruple.add_events(SLOT, &alice.deposit(100_000));
    let hash = network.mine(&mut alice).to_string();
    wait_for_update(&hash);

    let txid = alice.send(None, None).txid().to_string();
    wait_for_update(&txid);
    assert!(get(&format!("/tx/{txid}")).unwrap().contains("unconfirmed"));
    let last = network.mine(&mut alice).to_string();
    wait_for_update(&last);

    assert!(get("/").unwrap().contains(&last));
    assert!(get("/blocks?from=0").unwrap().contains(&hash));
    assert!(get("/block/0").unwrap().contains("deposit address"));
    let block = get(&format!("/block/{last}")).unwrap();
    assert!(block.contains(&hash) && block.contains(&txid));
    assert!(get(&format!("/tx/{txid}")).unwrap().contains(&last));
    for (query, title) in
        [("1", "block 1"), (&last, "block 1"), (&txid, "transaction")]
    {
        let page = get(&format!("/search?q={query}")).unwrap();
        assert!(page.contains(&format!("<title>{title} -")));
    }
    assert_eq!(get("/search?q=<script>"), Err(404));
    server.abort();
}
