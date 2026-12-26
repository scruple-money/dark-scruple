use bytemuck::TransparentWrapper as _;
use incrementalmerkletree::{Hashable, Level};

use scruple::drivechain::MAX_BUNDLE;

use crate::{
    consensus::WITHDRAWAL_WINDOW,
    state::{InvalidAnchor, InvalidBlock, InvalidBundle, InvalidTransaction},
    test_util::{MainEvents, TestChain},
    types::{
        Amount, Coinbase, Deposit, DepositAddress, MainBlock, MainBlockHash,
        Payout, PendingWithdrawal, ScrupleAddress, Transaction, Txid,
        Withdrawal, authorization, orchard as o,
    },
};

/// An attacker can make up a note that they own, build a private one-leaf
/// commitment tree, and take that tree's root as the bundle `anchor`. The
/// proof only shows that the spend is consistent with whatever anchor the
/// bundle declares, so it verifies. Consensus must additionally reject any
/// anchor that is not a known historical note commitment tree root, or else
/// arbitrary value could be withdrawn out of nothing.
fn build_forged_transaction() -> Transaction {
    // Fits in the i64 value balance
    const FORGED_GRAINS: u64 = 1_000_000 * 100_000_000;
    let mut rng = rand::rng();
    let sk = orchard::keys::SpendingKey::from_bytes([7; 32]).unwrap();
    let fvk = orchard::keys::FullViewingKey::from(&sk);
    // Any deposit note has the right shape
    let note = crate::types::Deposit {
        address: DepositAddress::from_fvk(&fvk),
        value: Amount::from_grains(FORGED_GRAINS),
    }
    .note(Default::default(), 0)
    .unwrap();
    // The auth path for the leftmost leaf is just the empty subtree root at
    // each level
    let auth_path = std::array::from_fn(|level| {
        <o::MerkleHashOrchard as Hashable>::empty_root(Level::from(level as u8))
    });
    let path = o::MerklePath::from_parts(0, auth_path);
    let anchor = o::Anchor::wrap(path.root(note.cmx().0));
    let mut builder =
        o::Builder::new(o::BundleFlags::ENABLED, false, anchor).unwrap();
    builder.add_spend(fvk.clone(), note, path).unwrap();
    let (orchard_bundle, _) = builder.build(&mut rng).unwrap().unwrap();
    let transaction = Transaction {
        orchard_bundle,
        withdrawal: Some(Withdrawal {
            receiver: "xsl1:0101010101010101010101010101010101010101010101010101010101010101"
                .parse()
                .unwrap(),
            payout: Amount::from_grains(FORGED_GRAINS),
        }),
        program: Vec::new(),
        payload: Vec::new(),
    }
    .create_proof(&mut rng)
    .unwrap();
    authorization::sign_transaction(
        &mut rng,
        &[o::SpendAuthorizingKey::from(&sk)],
        transaction,
    )
    .unwrap()
}

#[test]
fn forged_anchor_is_rejected() {
    let test = TestChain::new();
    let transaction = build_forged_transaction();
    // The proof and signatures are valid
    authorization::verify_transaction(&transaction).unwrap();
    {
        let rotxn = test.chain.env().read_txn().unwrap();
        let err = test
            .chain
            .state()
            .validate_transaction(&rotxn, &transaction)
            .unwrap()
            .unwrap_err();
        assert!(matches!(
            err,
            InvalidTransaction::Bundle(InvalidBundle::Anchor(
                InvalidAnchor::Unknown(_)
            ))
        ));
    }
    assert!(test.chain.submit_transaction(&transaction).is_err());
    let err = test
        .try_mine(
            MainEvents::default(),
            Coinbase::default(),
            vec![transaction],
        )
        .unwrap_err();
    assert!(matches!(
        err,
        InvalidBlock::Transaction {
            source: InvalidTransaction::Bundle(InvalidBundle::Anchor(
                InvalidAnchor::Unknown(_)
            )),
            ..
        }
    ));
    assert_eq!(test.tip(), None);
}

#[test]
fn coinbase_cannot_claim_more_than_the_fees() {
    let test = TestChain::new();
    let wallet = test.new_wallet("miner", 1);
    let coinbase = test.coinbase(wallet.get_new_address().unwrap(), 1);
    let err = test
        .try_mine(MainEvents::default(), coinbase, Vec::new())
        .unwrap_err();
    assert!(matches!(err, InvalidBlock::CoinbaseValue { .. }));
}

#[test]
fn bundle_is_open_during_the_window() {
    let test = TestChain::new();
    let state = test.chain.state();
    let withdrawal = |receiver: u8| Withdrawal {
        receiver: ScrupleAddress {
            version: 1,
            hash: [receiver; 32],
        },
        payout: Amount::from_grains(9000),
    };
    let mine = |paid: &[u8]| {
        let payouts = paid
            .iter()
            .map(|receiver| {
                let Withdrawal { receiver, payout } = withdrawal(*receiver);
                Payout {
                    receiver,
                    value: payout,
                }
            })
            .collect();
        let events = MainEvents {
            payouts,
            ..MainEvents::default()
        };
        test.try_mine(events, Coinbase::default(), Vec::new())
            .unwrap();
    };
    // Mine a block as if it had a transaction with a withdrawal
    let withdraw = |receiver: u8| {
        let mut rwtxn = test.chain.env().write_txn().unwrap();
        let position = state
            .next_withdrawal
            .try_get(&rwtxn, &())
            .unwrap()
            .unwrap_or(0);
        let pending = PendingWithdrawal {
            txid: Txid([receiver; 32]),
            height: test.tip().map_or(0, |(height, _)| height + 1),
            withdrawal: withdrawal(receiver),
        };
        state
            .pending_withdrawals
            .put(&mut rwtxn, &position, &pending)
            .unwrap();
        state
            .next_withdrawal
            .put(&mut rwtxn, &(), &(position + 1))
            .unwrap();
        rwtxn.commit().unwrap();
        mine(&[]);
    };
    let bundle = || {
        let rotxn = test.chain.env().read_txn().unwrap();
        let bundle = state.get_bundle(&rotxn).unwrap();
        bundle.iter().map(|p| p.txid.0[0]).collect::<Vec<_>>()
    };
    let is_open = || {
        let rotxn = test.chain.env().read_txn().unwrap();
        state.accepts_withdrawals(&rotxn).unwrap()
    };
    let is_open_for_payouts = |receiver: u8| {
        let rotxn = test.chain.env().read_txn().unwrap();
        let Withdrawal { receiver, payout } = withdrawal(receiver);
        let main_block = MainBlock {
            height: 0,
            prev_hash: MainBlockHash([0; 32]),
            timestamp: 0,
            deposits: Vec::new(),
            payouts: vec![Payout {
                receiver,
                value: payout,
            }],
        };
        let height = test.tip().unwrap().0 + 1;
        state
            .get_open_bundle(
                &rotxn,
                height,
                &[(MainBlockHash([1; 32]), main_block)],
            )
            .unwrap()
            .is_some()
    };
    assert!(is_open());
    // Nothing happens until the first withdrawal
    for _ in 0..WITHDRAWAL_WINDOW + 1 {
        mine(&[]);
    }
    assert!(is_open());

    // The window includes the block that opens it
    withdraw(1);
    withdraw(2);
    for _ in 2..WITHDRAWAL_WINDOW {
        assert!(bundle().is_empty());
        assert!(is_open());
        mine(&[]);
    }
    assert_eq!(bundle(), [1, 2]);
    assert!(!is_open());
    test.disconnect_tip();
    assert!(bundle().is_empty());
    assert!(is_open());
    mine(&[]);
    // It stays the same until everything is paid
    mine(&[]);
    assert_eq!(bundle(), [1, 2]);
    assert!(!is_open_for_payouts(1));
    mine(&[1]);
    assert_eq!(bundle(), [2]);
    assert!(!is_open());
    // A block that learns about the last payout can open the next bundle
    assert!(is_open_for_payouts(2));
    mine(&[2]);
    assert!(bundle().is_empty());
    assert!(is_open());

    // A full bundle does not wait for the end of the window
    let full: Vec<u8> = (1..=MAX_BUNDLE as u8).collect();
    for receiver in &full {
        assert!(bundle().is_empty());
        assert!(is_open());
        withdraw(*receiver);
    }
    assert_eq!(bundle(), full);
    assert!(!is_open());
    // It does not get others, although the window is not over
    mine(&[1]);
    assert_eq!(bundle(), full[1..]);
    assert!(!is_open());
    // Reorgs restore earlier bundles
    test.disconnect_tip();
    assert_eq!(bundle(), full);
}

/// Most frontiers are not kept, but computed again if they are needed
#[test]
fn old_frontiers_are_computed_again() {
    let test = TestChain::new();
    let wallet = test.new_wallet("wallet", 1);
    let address = wallet.get_internal_address().unwrap();
    let deposit_address = wallet.get_new_deposit_address().unwrap();
    // Neither deposits nor coinbases may be left out
    let mine = |height: u32| {
        let deposits = (0..height % 3).map(|_| Deposit {
            address: deposit_address,
            value: Amount::from_grains(1_000),
        });
        let events = MainEvents {
            deposits: deposits.collect(),
            ..MainEvents::default()
        };
        let coinbase = if height % 400 == 150 {
            test.coinbase(address, 0)
        } else {
            Coinbase::default()
        };
        test.try_mine(events, coinbase, Vec::new()).unwrap();
    };
    let state = test.chain.state();
    // Returns the heights at which frontiers are kept, which must be correct
    let check = || {
        let rotxn = test.chain.env().read_txn().unwrap();
        let (tip, _) = state.try_get_tip(&rotxn).unwrap().unwrap();
        let root_at = |height| {
            let hash = state.try_get_block_hash(&rotxn, height).unwrap();
            let archive = test.chain.archive();
            let header = archive.get_header(&rotxn, hash.unwrap()).unwrap();
            header.orchard_root
        };
        let frontier = state.get_frontier(&rotxn).unwrap();
        assert_eq!(root_at(tip), frontier.root().into());
        let kept = (0..=tip + 1).filter(|height| {
            let frontier = state.try_get_frontier_at(&rotxn, *height).unwrap();
            frontier.is_some_and(|frontier| {
                assert_eq!(root_at(*height), frontier.root().into());
                true
            })
        });
        kept.collect::<Vec<_>>()
    };
    (0..=1_150).for_each(mine);
    assert_eq!(check(), [0, 1_000, 1_150]);
    test.disconnect_tip();
    assert_eq!(check(), [0, 1_000, 1_149]);
    test.disconnect_tips(149);
    assert_eq!(check(), [0, 1_000]);
    // Starts at the multiple of the interval before the one that is gone
    test.disconnect_tips(10);
    assert_eq!(check(), [0, 990]);
    // It continues like before
    (991..=1_010).for_each(mine);
    assert_eq!(check(), [0, 1_000, 1_010]);
    // The tree is empty again without any block
    test.disconnect_tips(1_011);
    let rotxn = test.chain.env().read_txn().unwrap();
    let frontier = state.get_frontier(&rotxn).unwrap();
    assert_eq!(o::Anchor::empty_tree(), frontier.root().into());
}
