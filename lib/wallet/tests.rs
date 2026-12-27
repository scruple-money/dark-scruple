use crate::{
    chain::SubmitTransactionError,
    consensus::WITHDRAWAL_WINDOW,
    mempool::{Rejected, min_relay_fee},
    state::{InvalidBlock, InvalidBundle, InvalidTransaction},
    test_util::{MainEvents, TestChain},
    types::{
        Amount, BlockHash, Coinbase, Deposit, Payout, Transaction, Withdrawal,
        light,
    },
    wallet::{
        DEPOSIT_LOOKAHEAD, Error, NoteOrigin, Payment, Source, Wallet,
        WalletBlock,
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
    for _ in 0..2 {
        assert_eq!(wallet.get_address(0).unwrap(), first);
        assert_eq!(wallet.get_address(1).unwrap(), second);
    }
    assert_eq!(wallet.get_addresses().unwrap(), [first, second]);
    let restored = test.new_wallet("restored", 1);
    assert_eq!(restored.get_address(1).unwrap(), second);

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

/// Deposits can also be paid to the addresses of shielded payments
#[test]
fn deposits_to_any_address() {
    let test = TestChain::new();
    let wallet = test.new_wallet("wallet", 1);
    for address in [
        wallet.get_new_address().unwrap(),
        wallet.get_address(7).unwrap(),
    ] {
        let events = MainEvents {
            deposits: vec![Deposit {
                address: address.into(),
                value: Amount::from_grains(5_000),
            }],
            payouts: Vec::new(),
        };
        test.try_mine(events, Coinbase::default(), Vec::new())
            .unwrap();
    }
    let restored = test.new_wallet("restored", 1);
    for wallet in [&wallet, &restored] {
        wallet.sync(&test.chain).unwrap();
        assert_eq!(balance(wallet).0, 10_000);
    }
    let stranger = test.new_wallet("stranger", 2);
    stranger.sync(&test.chain).unwrap();
    assert_eq!(balance(&stranger).0, 0);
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

    let payment = Payment {
        address: bob.get_new_address().unwrap(),
        value: Amount::from_grains(30_000),
    };
    let fee = Amount::from_grains(10_000);
    assert!(matches!(
        alice.create_transaction(&mut rng, Some(payment.clone()), None, fee),
        Err(Error::NotEnoughFunds)
    ));
    // A deposit can be spent as soon as a block credits it
    test.try_mine(deposit(&alice, 100_000), Coinbase::default(), Vec::new())
        .unwrap();
    sync();
    assert_eq!(balance(&alice), (100_000, 100_000));
    assert_eq!(test.summary().1, Amount::from_grains(100_000));

    // Payment
    let transfer = alice
        .create_transaction(&mut rng, Some(payment), None, fee)
        .unwrap();
    assert!(test.chain.submit_transaction(&transfer).unwrap());
    assert!(!test.chain.submit_transaction(&transfer).unwrap());
    sync();
    assert_eq!(balance(&alice), (100_000, 0));
    assert_eq!(bob.get_unconfirmed_notes().unwrap().len(), 1);
    let before_transfer = test.summary();
    let coinbase = test.coinbase(miner.get_internal_address().unwrap(), 10_000);
    test.try_mine(MainEvents::default(), coinbase, vec![transfer.clone()])
        .unwrap();
    sync();
    assert_eq!(balance(&alice).0, 60_000);
    assert_eq!(balance(&bob).0, 30_000);
    assert_eq!(balance(&miner).0, 10_000);
    assert!(bob.get_unconfirmed_notes().unwrap().is_empty());
    let [note] = &bob.get_notes().unwrap()[..] else {
        panic!("expected a single note")
    };
    assert_eq!(note.origin, NoteOrigin::Transaction(transfer.txid()));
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
    assert_eq!(balance(&bob).0, 0);
    let with_pending = test.summary();
    assert_eq!(with_pending.1, Amount::from_grains(70_000));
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
    while test.tip().unwrap().0 > 0 {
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

/// Withdrawals compete for the next bundle, and can be replaced
#[test]
fn withdrawals_compete_in_the_mempool() {
    let mut rng = rand::rng();
    let test = TestChain::new();
    let alice = test.new_wallet("alice", 1);
    for _ in 0..3 {
        test.try_mine(deposit(&alice, 100_000), Coinbase::default(), vec![])
            .unwrap();
    }
    let sync = || alice.sync(&test.chain).unwrap();
    let grains = Amount::from_grains;
    let submit = |transaction: &Transaction| {
        let res = test.chain.submit_transaction(transaction);
        sync();
        match res {
            Ok(is_new) => {
                assert!(is_new);
                Ok(())
            }
            Err(SubmitTransactionError::Rejected(err)) => Err(err),
            Err(err) => panic!("{err:?}"),
        }
    };
    let in_mempool = |transaction: &Transaction| {
        let rotxn = test.chain.env().read_txn().unwrap();
        test.chain
            .mempool()
            .contains(&rotxn, transaction.txid())
            .unwrap()
    };
    let mine = |transactions: &[&Transaction]| {
        test.try_mine(
            MainEvents::default(),
            Coinbase::default(),
            transactions.iter().copied().cloned().collect(),
        )
        .map(|_| sync())
    };
    let withdrawal = |receiver: u8| Withdrawal {
        receiver: crate::types::ScrupleAddress {
            version: 1,
            hash: [receiver; 32],
        },
        payout: grains(20_000),
    };
    sync();

    // Blocks can include withdrawals, so only a higher fee replaces one
    let cheap = alice
        .create_transaction(&mut rng, None, Some(withdrawal(1)), grains(797))
        .unwrap();
    let size = cheap.canonical_size().unwrap();
    assert_eq!(size, 7975);
    assert_eq!(min_relay_fee(size), grains(798));
    assert!(matches!(submit(&cheap), Err(Rejected::MinRelayFee { .. })));
    let first = alice
        .create_transaction(&mut rng, None, Some(withdrawal(1)), grains(10_000))
        .unwrap();
    submit(&first).unwrap();
    let cancel = alice
        .cancel_transaction(&mut rng, first.txid(), grains(9500))
        .unwrap();
    assert!(matches!(
        submit(&cancel),
        Err(Rejected::ReplacementFee { .. })
    ));

    let duplicate = alice
        .create_transaction(&mut rng, None, Some(withdrawal(1)), grains(10_000))
        .unwrap();
    submit(&duplicate).unwrap();
    let second = alice
        .create_transaction(&mut rng, None, Some(withdrawal(2)), grains(30_000))
        .unwrap();
    submit(&second).unwrap();
    // Every note is used
    assert_eq!(balance(&alice), (300_000, 0));

    // A block has a single withdrawal, and miners choose the highest fee
    assert!(matches!(
        mine(&[&first, &second]),
        Err(InvalidBlock::WithdrawalLimit)
    ));
    let candidates = || {
        [&first, &duplicate, &second]
            .map(|tx| (tx.clone(), tx.get_fee().unwrap()))
            .to_vec()
    };
    let (selected, fees) =
        crate::chain::select_transactions(candidates(), Some(&[]));
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].txid(), second.txid());
    assert_eq!(fees, grains(30_000));
    let (selected, _) = crate::chain::select_transactions(candidates(), None);
    assert!(selected.is_empty());
    mine(&[&second]).unwrap();
    mine(&[&first]).unwrap();
    // A bundle cannot pay the same output twice
    assert!(matches!(
        mine(&[&duplicate]),
        Err(InvalidBlock::WithdrawalDuplicate(_))
    ));
    test.mine_empty(WITHDRAWAL_WINDOW as usize - 2);
    sync();
    assert!(matches!(
        mine(&[&duplicate]),
        Err(InvalidBlock::WithdrawalsClosed(_))
    ));

    // Withdrawals wait in the mempool until the bundle is paid, and still need
    // a higher fee in order to replace each other
    assert!(in_mempool(&duplicate));
    let same_fee = alice
        .bump_fee(&mut rng, &duplicate, grains(10_000))
        .unwrap();
    assert!(matches!(
        submit(&same_fee),
        Err(Rejected::ReplacementFee { .. })
    ));
    let bumped = alice
        .bump_fee(&mut rng, &duplicate, grains(20_000))
        .unwrap();
    assert_eq!(bumped.withdrawal, duplicate.withdrawal);
    assert_eq!(bumped.get_fee().unwrap(), grains(20_000));
    submit(&bumped).unwrap();
    assert!(!in_mempool(&duplicate));
    // Any fee cancels a withdrawal that cannot be included, for good
    let cancel = alice
        .cancel_transaction(&mut rng, bumped.txid(), grains(10_000))
        .unwrap();
    submit(&cancel).unwrap();
    assert!(!in_mempool(&bumped));
    assert!(matches!(
        submit(&bumped),
        Err(Rejected::WithdrawalsClosed { .. })
    ));

    // The block that settles the bundle can include the next withdrawal
    let events = MainEvents {
        deposits: Vec::new(),
        payouts: [1, 2]
            .map(|receiver| Payout {
                receiver: withdrawal(receiver).receiver,
                value: withdrawal(receiver).payout,
            })
            .to_vec(),
    };
    test.try_mine(events, Coinbase::default(), vec![bumped])
        .unwrap();
    sync();
    assert_eq!(test.summary().2, 1);
    assert!(!in_mempool(&cancel));
}

/// A replacement of a payment pays the same
#[test]
fn bump_payment() {
    let mut rng = rand::rng();
    let test = TestChain::new();
    let alice = test.new_wallet("alice", 1);
    let bob = test.new_wallet("bob", 2);
    test.try_mine(deposit(&alice, 100_000), Coinbase::default(), vec![])
        .unwrap();
    alice.sync(&test.chain).unwrap();
    let payment = Payment {
        address: bob.get_new_address().unwrap(),
        value: Amount::from_grains(30_000),
    };
    let original = alice
        .create_transaction(
            &mut rng,
            Some(payment),
            None,
            Amount::from_grains(10_000),
        )
        .unwrap();
    assert!(matches!(
        alice.bump_fee(&mut rng, &original, Amount::from_grains(20_000)),
        Err(Error::NotReplaceable(_))
    ));
    test.chain.submit_transaction(&original).unwrap();
    alice.sync(&test.chain).unwrap();
    // Another wallet with the same seed does not know the payment, and must
    // not replace it with a transaction that pays nobody
    let restored = test.new_wallet("restored", 1);
    restored.sync(&test.chain).unwrap();
    assert!(matches!(
        restored.bump_fee(&mut rng, &original, Amount::from_grains(20_000)),
        Err(Error::NotOurs(_))
    ));
    let bumped = alice
        .bump_fee(&mut rng, &original, Amount::from_grains(20_000))
        .unwrap();
    test.chain.submit_transaction(&bumped).unwrap();
    // The original pays less
    assert!(matches!(
        test.chain.submit_transaction(&original),
        Err(SubmitTransactionError::Rejected(
            Rejected::ReplacementFeeRate { .. }
        ))
    ));
    bob.sync(&test.chain).unwrap();
    let [note] = &bob.get_unconfirmed_notes().unwrap()[..] else {
        panic!("expected a single note")
    };
    assert_eq!(note.txid, bumped.txid());
    assert_eq!(note.note.value(), Amount::from_grains(30_000));
}

/// A wallet of an older version keeps its seed and addresses, but forgets the
/// notes of the blockchain that was replaced
#[test]
fn upgrade_keeps_the_seed() {
    let dir = temp_dir::TempDir::new().unwrap();
    let open = || Wallet::new(dir.path()).unwrap();
    let old_chain = TestChain::new();
    let wallet = open();
    wallet.set_seed(&[1; 64]).unwrap();
    old_chain
        .try_mine(deposit(&wallet, 7000), Coinbase::default(), vec![])
        .unwrap();
    old_chain.mine_empty(2);
    wallet.sync(&old_chain.chain).unwrap();
    assert_eq!(balance(&wallet).0, 7000);
    let addresses = wallet.get_deposit_addresses().unwrap();
    {
        let mut rwtxn = wallet.env.write_txn().unwrap();
        let old_version = crate::types::Version {
            major: 0,
            minor: 27,
            patch: 0,
        };
        wallet._version.put(&mut rwtxn, &(), &old_version).unwrap();
        rwtxn.commit().unwrap();
    }
    drop(wallet);

    let wallet = open();
    assert!(wallet.get_notes().unwrap().is_empty());
    assert_eq!(wallet.get_deposit_addresses().unwrap(), addresses);
    // The blockchain may also be the same
    wallet.sync(&old_chain.chain).unwrap();
    assert_eq!(balance(&wallet).0, 7000);
    let new_chain = TestChain::new();
    new_chain
        .try_mine(deposit(&wallet, 9000), Coinbase::default(), vec![])
        .unwrap();
    wallet.sync(&new_chain.chain).unwrap();
    assert_eq!(balance(&wallet).0, 9000);
}

/// Encodes blocks like the RPC server does
struct Remote<'a>(&'a TestChain);

impl Source for Remote<'_> {
    type Error = crate::chain::Error;

    fn block_hash(
        &self,
        height: u32,
    ) -> Result<Option<BlockHash>, Self::Error> {
        self.0.chain.block_hash(height)
    }

    fn blocks(&self, from: u32) -> Result<Vec<WalletBlock>, Self::Error> {
        let blocks = light::encode(&Source::blocks(&self.0.chain, from)?);
        Ok(light::decode(&blocks).unwrap())
    }

    fn mempool(&self) -> Result<Vec<Transaction>, Self::Error> {
        Source::mempool(&self.0.chain)
    }
}

#[test]
fn syncs_with_a_remote_node() {
    let test = TestChain::new();
    let wallet = test.new_wallet("wallet", 1);
    test.try_mine(deposit(&wallet, 7000), Coinbase::default(), Vec::new())
        .unwrap();
    wallet.sync(&Remote(&test)).unwrap();
    assert_eq!(balance(&wallet), (7000, 7000));

    let payment = Payment {
        address: wallet.get_new_address().unwrap(),
        value: Amount::from_grains(1000),
    };
    let transaction = wallet
        .create_transaction(
            rand::rng(),
            Some(payment),
            None,
            Amount::from_grains(500),
        )
        .unwrap();
    let coinbase = test.coinbase(wallet.get_internal_address().unwrap(), 500);
    test.try_mine(MainEvents::default(), coinbase, vec![transaction])
        .unwrap();
    wallet.sync(&Remote(&test)).unwrap();
    assert_eq!(balance(&wallet), (7000, 7000));
    assert_eq!(wallet.get_notes().unwrap().len(), 3);

    test.disconnect_tip();
    wallet.sync(&Remote(&test)).unwrap();
    assert_eq!(balance(&wallet), (7000, 7000));
    assert_eq!(wallet.get_notes().unwrap().len(), 1);
    assert_eq!(wallet.try_get_tip().unwrap(), test.tip());
}
