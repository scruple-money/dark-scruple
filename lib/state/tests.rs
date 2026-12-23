use bytemuck::TransparentWrapper as _;
use incrementalmerkletree::{Hashable, Level};

use crate::{
    state::{InvalidAnchor, InvalidBlock, InvalidBundle, InvalidTransaction},
    test_util::{MainEvents, TestChain},
    types::{
        Amount, Coinbase, DepositAddress, Transaction, Withdrawal,
        authorization, orchard as o,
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
