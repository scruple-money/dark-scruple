use scruple::{
    mergemine::{self, aux_leaf, aux_root, commitment_address},
    params::NetworkParams,
    pow::{RandomXEngine, genesis_randomx_seed, hash_meets_target},
    types::{
        Block as ScrupleBlock, BlockHeader, Transaction as ScrupleTransaction,
    },
};

use crate::{
    chain::{Chain, Error},
    test_util::{MockScruple, TestChain, dummy_aux_proof},
    types::{
        AuxProof, Block, BlockHash, Body, Header, MainBlockHash, MainRef,
        orchard::Anchor,
    },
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
        time: main_ref.height,
        bits: chain.archive().next_bits(&rotxn, parent_hash).unwrap(),
        merkle_root: Body::default().compute_merkle_root(),
        orchard_root: Anchor::empty_tree(),
    }
}

/// Create a single proof of work that commits to all of the headers.
/// Returns the proof for each of them.
fn mine(chain: &Chain, headers: &[Header]) -> Vec<AuxProof> {
    const HEIGHT: u64 = 1;
    let miner_pk = [7; 83];
    let leaves: Vec<_> = headers
        .iter()
        .map(|header| aux_leaf(chain.chain_id(), &header.hash().0))
        .collect();
    let address = commitment_address(&miner_pk, &aux_root(&leaves));
    let transactions =
        vec![ScrupleTransaction::new_coinbase_to(HEIGHT, 2, address, 1)];
    let mut block = ScrupleBlock {
        header: BlockHeader {
            version: 1,
            prev_hash: [0; 32],
            merkle_root: ScrupleBlock::compute_merkle_root(&transactions),
            timestamp: 0,
            target_bits: 0,
            nonce: 0,
        },
        transactions,
    };
    let network = chain.main_chain().network();
    let seed =
        genesis_randomx_seed(&NetworkParams::for_network(network.into()));
    let mut engine = RandomXEngine::new();
    loop {
        let hash = engine.hash_header(seed, &block.header).unwrap();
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
    let proofs = mine(chain, &[parent.clone(), child.clone()]);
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
    child.aux_proof =
        mine(chain, std::slice::from_ref(&child.header)).remove(0);
    assert!(chain.store_block(&child).unwrap());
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
    let scruple = MockScruple::new();
    let main_refs: Vec<_> =
        std::iter::successors(Some(MainRef::default()), |parent| {
            Some(scruple.add_block(*parent, Vec::new()))
        })
        .skip(1)
        .take(3)
        .collect();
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
