use scruple::params::Network;

use crate::{
    chain::{Chain, Error, RESERVED_BODY_SIZE},
    consensus::MAX_FUTURE_BLOCK_TIME,
    state::InvalidBlock,
    test_util::{FakeScruple, TestChain, dummy_aux_proof},
    types::{
        Block, BlockHash, Body, Header, MainBlockHash, MainRef, orchard::Anchor,
    },
    util::unix_time,
};

fn header(
    chain: &Chain,
    parent: Option<(u32, BlockHash)>,
    main_ref: MainRef,
) -> Header {
    let rotxn = chain.env().read_txn().unwrap();
    let parent_hash = parent.map(|(_, hash)| hash);
    Header {
        height: parent.map_or(0, |(height, _)| height + 1),
        prev_side_hash: parent_hash,
        main_ref,
        time: parent.map_or(1, |(height, _)| u64::from(height) + 2),
        bits: chain.archive().next_bits(&rotxn, parent_hash).unwrap(),
        merkle_root: Body::default().compute_merkle_root(),
        orchard_root: Anchor::empty_tree(),
    }
}

/// The work of a block must not count for its descendants as well
#[test]
fn proof_of_work_counts_for_a_single_block() {
    let test = TestChain::new();
    let chain = &test.chain;
    let main_ref = MainRef::default();
    let parent = header(chain, None, main_ref);
    // The best that can be done before mining the parent is to refer to its
    // header
    let mut child = header(chain, None, main_ref);
    child.height = 1;
    child.prev_side_hash = Some(BlockHash(parent.hash().0));
    let proofs = test
        .scruple
        .prove(chain.chain_id(), &[parent.clone(), child.clone()]);
    let [parent, child] =
        [(parent, &proofs[0]), (child, &proofs[1])].map(|(header, proof)| {
            Block {
                header,
                aux_proof: proof.clone(),
                body: Body::default(),
            }
        });
    assert!(chain.store_block(&parent).unwrap());
    assert!(matches!(
        chain.store_block(&child),
        Err(Error::MissingParent(_))
    ));
    // Referring to the mined parent changes the child, so that the proof does
    // not commit to it any more
    let mut child = child;
    child.header = header(chain, Some((0, parent.hash())), main_ref);
    assert!(matches!(
        chain.store_block(&child),
        Err(Error::ProofOfWork { .. })
    ));
    // It has to be mined by itself
    child.aux_proof = test
        .scruple
        .prove(chain.chain_id(), std::slice::from_ref(&child.header))
        .remove(0);
    assert!(chain.store_block(&child).unwrap());
}

/// The time of a block must exceed the median of its ancestors, and must not
/// be too far in the future
#[test]
fn block_time_is_limited() {
    let test = TestChain::new();
    let chain = &test.chain;
    let main_ref = MainRef::default();
    let parent = (0..12)
        .fold(None, |parent, _| Some(store(chain, parent, main_ref)))
        .unwrap();
    let try_store = |time: u64| {
        let block = Block {
            header: Header {
                time,
                ..header(chain, Some(parent), main_ref)
            },
            aux_proof: dummy_aux_proof(),
            body: Body::default(),
        };
        chain.store_block(&block).unwrap_err()
    };
    // The times of the ancestors are 1 to 12, but only the last 11 count
    let err = try_store(7);
    assert!(err.is_peer_fault());
    assert!(matches!(
        err,
        Error::InvalidBlock { source, .. }
            if matches!(*source, InvalidBlock::Time { time: 7, median: 7 })
    ));
    let limit = unix_time() + MAX_FUTURE_BLOCK_TIME;
    let err = try_store(limit + 100);
    // The clock of either node may be wrong
    assert!(!err.is_peer_fault() && !err.is_fatal());
    assert!(matches!(err, Error::TimeInFuture { .. }));
    // These get as far as the proof of work, which is missing
    for time in [8, limit] {
        assert!(matches!(try_store(time), Error::ProofOfWork { .. }));
    }
}

/// A coinbase must fit into the space that transactions leave for it
#[test]
fn coinbase_fits_into_reserved_size() {
    let test = TestChain::new();
    let wallet = test.new_wallet("wallet", 1);
    let address = wallet.get_internal_address().unwrap();
    let body = Body {
        coinbase: test.coinbase(address, 1),
        transactions: Vec::new(),
    };
    let size = body.canonical_size().unwrap();
    assert!(size <= RESERVED_BODY_SIZE, "{size}");
}

/// Store a block as if it had been mined
fn store(
    chain: &Chain,
    parent: Option<(u32, BlockHash)>,
    main_ref: MainRef,
) -> (u32, BlockHash) {
    let block = Block {
        header: header(chain, parent, main_ref),
        aux_proof: dummy_aux_proof(),
        body: Body::default(),
    };
    let mut rwtxn = chain.env().write_txn().unwrap();
    chain.archive().put_block(&mut rwtxn, &block).unwrap();
    rwtxn.commit().unwrap();
    (block.header.height, block.hash())
}

/// A block that refers to a scruple block that does not exist must not keep
/// nodes from following the chain, even if it has a descendant that refers to
/// an active scruple block
#[test]
fn unknown_scruple_block_does_not_stall() {
    let scruple = FakeScruple::new();
    let main_refs = [(); 3].map(|()| scruple.add_block(Vec::new()));
    for unknown_height in 1..=2 {
        let test = TestChain::with_scruple(&scruple);
        let chain = &test.chain;
        let genesis = store(chain, None, main_refs[0]);
        assert!(chain.activate_best_chain().unwrap());
        assert_eq!(test.tip(), Some(genesis));

        let unknown = MainRef {
            height: unknown_height,
            hash: MainBlockHash([0xee; 32]),
        };
        let bad = store(chain, Some(genesis), unknown);
        let bad_child = store(chain, Some(bad), main_refs[1]);
        assert!(!chain.activate_best_chain().unwrap());
        assert_eq!(test.tip(), Some(genesis));
        {
            let rotxn = chain.env().read_txn().unwrap();
            assert!(chain.archive().is_invalid(&rotxn, bad_child.1).unwrap());
        }

        // Several blocks at once, which are connected in the right order
        let good = store(chain, Some(genesis), main_refs[1]);
        let good = store(chain, Some(good), main_refs[1]);
        let good = store(chain, Some(good), main_refs[2]);
        assert!(chain.activate_best_chain().unwrap());
        assert_eq!(test.tip(), Some(good));
    }
}

/// Scruple is only needed the first time, but must not be replaced by a node
/// that is on another chain
#[test]
fn data_belongs_to_a_single_chain() {
    let test = TestChain::new();
    let env = test.chain.env().clone();
    let open = |slot| Chain::new(env.clone(), test.scruple.source(slot));
    let chain_id = *test.chain.chain_id();
    assert_eq!(*open(0).unwrap().chain_id(), chain_id);
    assert!(matches!(open(1), Err(Error::WrongSlot { .. })));

    test.scruple.stop();
    let chain = open(0).unwrap();
    assert_eq!(*chain.chain_id(), chain_id);
    assert!(!chain.get_candidate(0).unwrap_err().is_fatal());

    test.scruple.start(Network::Testnet);
    assert!(chain.get_candidate(0).unwrap_err().is_fatal());
    assert!(open(0).is_err_and(|err| err.is_fatal()));

    test.scruple.start(Network::Devnet);
    assert!(chain.get_candidate(0).is_ok());
}
