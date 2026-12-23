use bytemuck::TransparentWrapper as _;
use incrementalmerkletree::{Hashable, Level};

use crate::{
    state::{InvalidAnchor, InvalidBlock, InvalidBundle, InvalidTransaction},
    test_util::{MainEvents, TestChain},
    types::{
        Amount, Coinbase, DepositAddress, Payout, PendingWithdrawal,
        ScrupleAddress, Transaction, Txid, Withdrawal, authorization,
        orchard as o,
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
    let (orchard_bundle, _) = builder
        .build(&mut rng, Some(fvk.to_ovk(o::Scope::Internal)))
        .unwrap()
        .unwrap();
    let transaction = Transaction {
        orchard_bundle,
        withdrawal: Some(Withdrawal {
            receiver: "xsl1:0101010101010101010101010101010101010101010101010101010101010101"
                .parse()
                .unwrap(),
            payout: Amount::from_grains(FORGED_GRAINS),
        }),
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
fn bundle_stays_the_same_until_it_is_paid() {
    let test = TestChain::new();
    let state = test.chain.state();
    let withdrawal = |receiver: u8| Withdrawal {
        receiver: ScrupleAddress {
            version: 1,
            hash: [receiver; 32],
        },
        payout: Amount::from_grains(9000),
    };
    // As if a transaction had added it
    let withdraw = |receiver: u8| {
        let mut rwtxn = test.chain.env().write_txn().unwrap();
        let position = state
            .next_withdrawal
            .try_get(&rwtxn, &())
            .unwrap()
            .unwrap_or(0);
        let pending = PendingWithdrawal {
            txid: Txid([receiver; 32]),
            height: 0,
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
    };
    let bundle = || {
        let rotxn = test.chain.env().read_txn().unwrap();
        let bundle = state.get_bundle(&rotxn).unwrap();
        bundle.iter().map(|p| p.txid.0[0]).collect::<Vec<_>>()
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
    mine(&[]);
    assert!(bundle().is_empty());
    withdraw(1);
    withdraw(2);
    mine(&[]);
    assert_eq!(bundle(), [1, 2]);
    // Later withdrawals wait for the next bundle
    withdraw(3);
    withdraw(4);
    withdraw(3);
    mine(&[]);
    assert_eq!(bundle(), [1, 2]);
    // Whatever was paid must not be paid again
    mine(&[1]);
    assert_eq!(bundle(), [2]);
    // Paying the bundle picks the next one, without duplicates
    mine(&[2]);
    assert_eq!(bundle(), [3, 4]);
    mine(&[3, 4]);
    assert_eq!(bundle(), [3]);
    mine(&[3]);
    assert!(bundle().is_empty());
    // Reorgs restore earlier bundles
    for expected in [vec![3], vec![3, 4], vec![2], vec![1, 2], vec![1, 2]] {
        test.disconnect_tip();
        assert_eq!(bundle(), expected);
    }
}
