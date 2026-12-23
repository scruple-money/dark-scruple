use crate::{
    state::{InvalidBlock, InvalidBundle, InvalidTransaction},
    test_util::{MainEvents, TestChain},
    types::{Amount, Coinbase, Deposit, Payout, Withdrawal},
    wallet::{
        ANCHOR_DEPTH, DEPOSIT_LOOKAHEAD, Error, NoteOrigin, Payment, Wallet,
    },
};

const RECEIVER: &str =
    "xsl1:0101010101010101010101010101010101010101010101010101010101010101";

fn deposit(wallet: &Wallet, value: u64) -> MainEvents {
    MainEvents {
        deposits: vec![Deposit {
            address: wallet.get_new_deposit_address().unwrap(),
            value: Amount::from_grains(value),
        }],
        payouts: Vec::new(),
    }
}

/// Total and available balance
fn balance(wallet: &Wallet) -> (u64, u64) {
    let balance = wallet.get_balance().unwrap();
    (balance.total.to_grains(), balance.available.to_grains())
}

#[test]
fn addresses() {
    let test = TestChain::new();
    let wallet = test.new_wallet("wallet", 1);
    let first = wallet.get_or_generate_last_address().unwrap();
    assert_eq!(wallet.get_or_generate_last_address().unwrap(), first);
    let second = wallet.get_new_address().unwrap();
    assert_ne!(first, second);
    assert_eq!(wallet.get_or_generate_last_address().unwrap(), second);
    assert_eq!(wallet.get_addresses().unwrap(), [first, second]);

    let deposit_addresses: Vec<_> = (0..3)
        .map(|_| wallet.get_new_deposit_address().unwrap())
        .collect();
    assert_ne!(deposit_addresses[0], deposit_addresses[1]);
    assert_eq!(wallet.get_deposit_addresses().unwrap(), deposit_addresses);

    assert!(wallet.set_seed(&[1; 64]).is_ok());
    assert!(matches!(
        wallet.set_seed(&[2; 64]),
        Err(Error::SeedAlreadyExists)
    ));
}

/// Deposits must be found after restoring a wallet from its seed, although the
/// new wallet does not know which addresses were given out
#[test]
fn restored_wallet_finds_deposits() {
    let test = TestChain::new();
    let wallet = test.new_wallet("wallet", 1);
    for _ in 1..DEPOSIT_LOOKAHEAD {
        wallet.get_new_deposit_address().unwrap();
    }
    for value in [7000, 8000] {
        test.try_mine(deposit(&wallet, value), Coinbase::default(), Vec::new())
            .unwrap();
    }
    let restored = test.new_wallet("restored", 1);
    restored.sync(&test.chain).unwrap();
    assert_eq!(balance(&restored).0, 15_000);
    assert_eq!(
        restored.get_deposit_addresses().unwrap(),
        wallet.get_deposit_addresses().unwrap()
    );
    let stranger = test.new_wallet("stranger", 2);
    stranger.sync(&test.chain).unwrap();
    assert_eq!(balance(&stranger).0, 0);
}

/// Deposit, payment, fees, and withdrawal, and undoing all of it
#[test]
fn lifecycle() {
    let mut rng = rand::rng();
    let test = TestChain::new();
    let alice = test.new_wallet("alice", 1);
    let bob = test.new_wallet("bob", 2);
    let miner = test.new_wallet("miner", 3);
    let sync = || {
        for wallet in [&alice, &bob, &miner] {
            wallet.sync(&test.chain).unwrap();
        }
    };
    let initial = test.summary();

    test.try_mine(deposit(&alice, 100_000), Coinbase::default(), Vec::new())
        .unwrap();
    test.mine_empty(ANCHOR_DEPTH as usize - 1);
    sync();
    assert_eq!(balance(&alice), (100_000, 0));
    assert_eq!(test.summary().1, Amount::from_grains(100_000));
    let payment = Payment {
        address: bob.get_new_address().unwrap(),
        value: Amount::from_grains(30_000),
        memo: {
            let mut memo = [0; 512];
            memo[..5].copy_from_slice(b"hello");
            memo
        },
    };
    let fee = Amount::from_grains(10);
    assert!(matches!(
        alice.create_transaction(&mut rng, Some(payment.clone()), None, fee),
        Err(Error::NotEnoughFunds)
    ));
    test.mine_empty(1);
    sync();
    assert_eq!(balance(&alice), (100_000, 100_000));

    // Payment
    let transfer = alice
        .create_transaction(&mut rng, Some(payment), None, fee)
        .unwrap();
    assert!(test.chain.submit_transaction(&transfer).unwrap());
    assert!(!test.chain.submit_transaction(&transfer).unwrap());
    sync();
    assert_eq!(balance(&alice), (100_000, 0));
    assert_eq!(bob.get_unconfirmed_notes().unwrap()[0].memo, b"hello");
    let before_transfer = test.summary();
    let coinbase = test.coinbase(miner.get_internal_address().unwrap(), 10);
    test.try_mine(MainEvents::default(), coinbase, vec![transfer.clone()])
        .unwrap();
    sync();
    assert_eq!(balance(&alice).0, 69_990);
    assert_eq!(balance(&bob).0, 30_000);
    assert_eq!(balance(&miner).0, 10);
    assert!(bob.get_unconfirmed_notes().unwrap().is_empty());
    let [note] = &bob.get_notes().unwrap()[..] else {
        panic!("expected a single note")
    };
    assert_eq!(note.origin, NoteOrigin::Transaction(transfer.txid()));
    assert_eq!(note.memo, b"hello");
    assert_eq!(test.summary().1, Amount::from_grains(100_000));

    // The same notes cannot be spent again
    let err = test
        .try_mine(
            MainEvents::default(),
            Coinbase::default(),
            vec![transfer.clone()],
        )
        .unwrap_err();
    assert!(matches!(
        err,
        InvalidBlock::Transaction {
            source: InvalidTransaction::Bundle(
                InvalidBundle::NullifierDoubleSpent(_)
            ),
            ..
        }
    ));

    // Withdrawal
    test.mine_empty(ANCHOR_DEPTH as usize);
    sync();
    let withdrawal = Withdrawal {
        receiver: RECEIVER.parse().unwrap(),
        payout: Amount::from_grains(20_000),
    };
    let burn = bob
        .create_transaction(&mut rng, None, Some(withdrawal), fee)
        .unwrap();
    assert_eq!(burn.get_fee().unwrap(), fee);
    // Nobody claims the fee
    test.try_mine(
        MainEvents::default(),
        Coinbase::default(),
        vec![burn.clone()],
    )
    .unwrap();
    sync();
    assert_eq!(balance(&bob).0, 9_990);
    let with_pending = test.summary();
    assert_eq!(with_pending.1, Amount::from_grains(79_990));
    assert_eq!(with_pending.2, 1);
    // A payout of a different amount belongs to someone else
    let payout = |value| MainEvents {
        deposits: Vec::new(),
        payouts: vec![Payout {
            receiver: withdrawal.receiver,
            value: Amount::from_grains(value),
        }],
    };
    test.try_mine(payout(19_999), Coinbase::default(), Vec::new())
        .unwrap();
    assert_eq!(test.summary(), with_pending);
    test.try_mine(payout(20_000), Coinbase::default(), Vec::new())
        .unwrap();
    assert_eq!(test.summary().2, 0);

    // Undo everything
    test.disconnect_tip();
    assert_eq!(test.summary(), with_pending);
    while test.tip().unwrap().0 > ANCHOR_DEPTH {
        test.disconnect_tip();
    }
    assert_eq!(test.summary(), before_transfer);
    sync();
    assert_eq!(balance(&alice), (100_000, 100_000));
    assert_eq!(balance(&bob), (0, 0));
    assert_eq!(balance(&miner), (0, 0));
    // The payment is valid again
    test.try_mine(MainEvents::default(), Coinbase::default(), vec![transfer])
        .unwrap();
    sync();
    assert_eq!(balance(&bob).0, 30_000);
    while test.tip().is_some() {
        test.disconnect_tip();
    }
    assert_eq!(test.summary(), initial);
    sync();
    assert_eq!(balance(&alice), (0, 0));
}
