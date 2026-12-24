//! A hash time-locked contract, made of two pre-signed transactions that
//! spend the same escrow note: a claim that needs a preimage, and a refund
//! that needs a height.
//!
//! The escrow note belongs to a 2-of-2 FROST key of Alice and Bob, which they
//! generate together, so that neither ever knows it. Neither can spend the
//! note alone, so only the two transactions that they signed together can
//! move it. A watch-only wallet of the key creates the transactions.
//!
//! Alice and Bob sign both transactions before Alice funds the escrow, so
//! that Alice never risks that Bob holds her funds hostage: the anchor and
//! the Merkle path of the escrow note are not signed, and are set once the
//! funding is mined.

use std::collections::BTreeMap;

use rand_core_06::OsRng;
use sha2::{Digest as _, Sha256};

use crate::{
    chain::SubmitTransactionError,
    frost_redpallas::{
        Identifier, SigningPackage,
        keys::{self, dkg},
        rerandomized::{self, RandomizedParams, Randomizer},
        round1,
    },
    mempool::{MAX_STANDARD_PROGRAM_SIZE, Rejected},
    state::{InvalidBlock, InvalidBundle, InvalidTransaction},
    test_util::{MainEvents, TestChain},
    types::{
        Amount, Coinbase, Deposit, Transaction, UnsignedTransaction,
        orchard::{
            ExternalSigningError, FullViewingKey, Note, Scope, SpendingKey,
        },
        program::{self, Error as ProgramError},
    },
    wallet::{ANCHOR_DEPTH, Error as WalletError, Payment, Wallet},
};

/// Key shares of Alice and Bob
struct TwoOfTwo {
    shares: [keys::KeyPackage; 2],
    public: keys::PublicKeyPackage,
}

impl TwoOfTwo {
    /// Distributed key generation: each party only learns its own share.
    /// Each round's packages would travel between Alice and Bob.
    fn generate() -> Self {
        let ids: [Identifier; 2] = [1u16, 2].map(|id| id.try_into().unwrap());
        let round1 = ids.map(|id| dkg::part1(id, 2, 2, OsRng).unwrap());
        let received1 = |me: Identifier| {
            ids.iter()
                .zip(&round1)
                .filter(|(id, _)| **id != me)
                .map(|(id, (_, package))| (*id, package.clone()))
                .collect::<BTreeMap<_, _>>()
        };
        let round2 = ids.map(|me| {
            let (secret, _) =
                round1.iter().zip(ids).find(|(_, id)| *id == me).unwrap().0;
            dkg::part2(secret.clone(), &received1(me)).unwrap()
        });
        let parts = ids.map(|me| {
            let (secret, _) =
                &round2[ids.iter().position(|id| *id == me).unwrap()];
            let received2 = ids
                .iter()
                .zip(&round2)
                .filter(|(id, _)| **id != me)
                .map(|(id, (_, packages))| (*id, packages[&me].clone()))
                .collect();
            dkg::part3(secret, &received1(me), &received2).unwrap()
        });
        let [(alice, public), (bob, bobs_public)] = parts;
        assert_eq!(public, bobs_public);
        Self {
            shares: [alice, bob],
            public,
        }
    }

    /// The group key is the note's spend validating key `ak`. Alice and Bob
    /// share the rest of the full viewing key, which only lets them see the
    /// note.
    fn full_viewing_key(&self) -> FullViewingKey {
        let ak = self.public.verifying_key().serialize().unwrap();
        let shared =
            FullViewingKey::from(&SpendingKey::from_bytes([42; 32]).unwrap())
                .to_bytes();
        let mut bytes = [0; 96];
        bytes[..32].copy_from_slice(&ak);
        bytes[32..].copy_from_slice(&shared[32..]);
        FullViewingKey::from_bytes(&bytes)
            .expect("the group key has an even y-coordinate, as Orchard needs")
    }

    /// Both parties sign each spend, under its randomized key
    fn sign(&self, transaction: &mut UnsignedTransaction) {
        let message = transaction.txid().0;
        for request in transaction.signing_requests() {
            let randomizer = Randomizer::deserialize(&request.alpha).unwrap();
            let params = RandomizedParams::from_randomizer(
                self.public.verifying_key(),
                randomizer,
            );
            assert_eq!(
                params.randomized_verifying_key().serialize().unwrap(),
                request.rk
            );
            let commits = self
                .shares
                .each_ref()
                .map(|share| round1::commit(share.signing_share(), &mut OsRng));
            let package = SigningPackage::new(
                self.shares
                    .iter()
                    .zip(&commits)
                    .map(|(share, (_, commitments))| {
                        (*share.identifier(), *commitments)
                    })
                    .collect(),
                &message,
            );
            let signature_shares = self
                .shares
                .iter()
                .zip(&commits)
                .map(|(share, (nonces, _))| {
                    let signature_share =
                        rerandomized::sign(&package, nonces, share, randomizer)
                            .unwrap();
                    (*share.identifier(), signature_share)
                })
                .collect();
            let signature = rerandomized::aggregate(
                &package,
                &signature_shares,
                &self.public,
                &params,
            )
            .unwrap();
            let signature: [u8; 64] =
                signature.serialize().unwrap().try_into().unwrap();
            transaction
                .apply_signature(request.action, signature)
                .unwrap();
        }
    }
}

const ESCROW: u64 = 50_000;
const FEE: u64 = 10_000;
/// What the claim or the refund pays
const LOCKED: u64 = ESCROW - FEE;

struct Htlc {
    test: TestChain,
    alice: Wallet,
    bob: Wallet,
    /// Watch-only wallet of the escrow key
    escrow: Wallet,
    key: TwoOfTwo,
    /// The escrow note
    note: Note,
    preimage: [u8; 32],
    hash: [u8; 32],
    /// First height at which the refund is valid
    timeout: u32,
    /// Pays Bob, with the preimage
    claim: Transaction,
    /// Pays Alice back, after the timeout
    refund: Transaction,
}

impl Htlc {
    /// Alice locks `ESCROW` grains, which Bob can claim by revealing the
    /// preimage. Otherwise Alice gets them back four blocks after the escrow
    /// note is spendable.
    fn new() -> Self {
        let mut rng = rand::rng();
        let test = TestChain::new();
        let alice = test.new_wallet("alice", 1);
        let bob = test.new_wallet("bob", 2);
        let deposit = MainEvents {
            deposits: vec![Deposit {
                address: alice.get_new_deposit_address().unwrap(),
                value: Amount::from_grains(100_000),
            }],
            payouts: Vec::new(),
        };
        test.try_mine(deposit, Coinbase::default(), Vec::new())
            .unwrap();
        test.mine_empty(ANCHOR_DEPTH as usize);
        alice.sync(&test.chain).unwrap();

        // Alice and Bob generate the escrow key together
        let key = TwoOfTwo::generate();
        let fvk = key.full_viewing_key();
        let escrow = test.new_watch_only_wallet("escrow", &fvk);

        // Alice creates the funding, but keeps it. Its output is the escrow
        // note, which Alice and Bob decrypt with the escrow key.
        let funding = alice
            .create_transaction(
                &mut rng,
                Some(Payment {
                    address: escrow.get_new_address().unwrap(),
                    value: Amount::from_grains(ESCROW),
                }),
                None,
                Amount::from_grains(FEE),
            )
            .unwrap();
        let [(_, note)] = funding
            .orchard_bundle
            .decrypt_outputs_with_keys(&[fvk.to_ivk(Scope::External)])[..]
        else {
            panic!("expected the escrow note")
        };
        assert_eq!(note.value().to_grains(), ESCROW);

        // They sign the claim and the refund, before the escrow note exists
        let preimage = [7; 32];
        let hash: [u8; 32] = Sha256::digest(preimage).into();
        let funded_at = test.tip().unwrap().0 + 1;
        let timeout = funded_at + ANCHOR_DEPTH + 4;
        let claim =
            presign(&escrow, &key, note, &bob, program::hashlock(&hash));
        let refund =
            presign(&escrow, &key, note, &alice, program::timelock(timeout));
        let (claim_txid, refund_txid) = (claim.txid(), refund.txid());
        // and none can be completed yet
        let early = escrow
            .create_unsigned_transaction(
                &mut rng,
                vec![note],
                Payment {
                    address: bob.get_new_address().unwrap(),
                    value: Amount::from_grains(LOCKED),
                },
                Amount::from_grains(FEE),
                Vec::new(),
            )
            .unwrap();
        assert!(matches!(
            escrow.finish_unsigned_transaction(&mut rng, early),
            Err(WalletError::NotEnoughFunds)
        ));

        // Holding the refund, Alice funds the escrow
        test.chain.submit_transaction(&funding).unwrap();
        test.try_mine(
            MainEvents::default(),
            Coinbase::default(),
            vec![funding],
        )
        .unwrap();
        assert_eq!(test.tip().unwrap().0, funded_at);
        test.mine_empty(ANCHOR_DEPTH as usize);

        // Now the escrow wallet knows the Merkle path of the escrow note, and
        // completes both transactions, without changing what they signed
        escrow.sync(&test.chain).unwrap();
        let claim =
            escrow.finish_unsigned_transaction(&mut rng, claim).unwrap();
        let refund = escrow
            .finish_unsigned_transaction(&mut rng, refund)
            .unwrap();
        assert_eq!(claim.txid(), claim_txid);
        assert_eq!(refund.txid(), refund_txid);
        // Both spend the escrow note. Their other nullifiers belong to the
        // dummy spends that pad Orchard bundles.
        let nullifier = note.nullifier(&fvk);
        assert!(claim.orchard_bundle.nullifiers().any(|nf| *nf == nullifier));
        assert!(
            refund
                .orchard_bundle
                .nullifiers()
                .any(|nf| *nf == nullifier)
        );
        Self {
            test,
            alice,
            bob,
            escrow,
            key,
            note,
            preimage,
            hash,
            timeout,
            claim,
            refund,
        }
    }

    fn submit(
        &self,
        transaction: &Transaction,
    ) -> Result<(), SubmitTransactionError> {
        let is_new = self.test.chain.submit_transaction(transaction)?;
        assert!(is_new);
        Ok(())
    }

    fn mine(&self, transaction: &Transaction) -> Result<(), InvalidBlock> {
        self.test
            .try_mine(
                MainEvents::default(),
                Coinbase::default(),
                vec![transaction.clone()],
            )
            .map(|_| ())
    }

    fn next_height(&self) -> u32 {
        self.test.tip().unwrap().0 + 1
    }

    fn balance(&self, wallet: &Wallet) -> u64 {
        wallet.sync(&self.test.chain).unwrap();
        wallet.get_balance().unwrap().total.to_grains()
    }

    fn with_preimage(&self, preimage: &[u8]) -> Transaction {
        Transaction {
            payload: vec![preimage.to_vec()],
            ..self.claim.clone()
        }
    }
}

/// The escrow wallet creates a transaction that spends the escrow note to
/// `payee`, and Alice and Bob sign it. The note need not be mined yet.
fn presign(
    escrow: &Wallet,
    key: &TwoOfTwo,
    note: Note,
    payee: &Wallet,
    program: Vec<u8>,
) -> UnsignedTransaction {
    let mut unsigned = escrow
        .create_unsigned_transaction(
            rand::rng(),
            vec![note],
            Payment {
                address: payee.get_new_address().unwrap(),
                value: Amount::from_grains(LOCKED),
            },
            Amount::from_grains(FEE),
            program,
        )
        .unwrap();
    key.sign(&mut unsigned);
    unsigned
}

fn is_unsatisfied(err: &SubmitTransactionError) -> bool {
    matches!(
        err,
        SubmitTransactionError::Invalid(InvalidTransaction::Program(
            ProgramError::Unsatisfied { .. }
                | ProgramError::StackUnderflow { .. }
        ))
    )
}

fn is_double_spend(err: &SubmitTransactionError) -> bool {
    matches!(
        err,
        SubmitTransactionError::Invalid(InvalidTransaction::Bundle(
            InvalidBundle::NullifierDoubleSpent(_)
        ))
    )
}

fn is_unsatisfied_in_block(err: &InvalidBlock) -> bool {
    matches!(
        err,
        InvalidBlock::Transaction {
            source: InvalidTransaction::Program(
                ProgramError::Unsatisfied { .. }
            ),
            ..
        }
    )
}

/// Bob reveals the preimage to claim, and Alice learns it from the chain
#[test]
fn htlc_claim() {
    let htlc = Htlc::new();
    assert_eq!(htlc.balance(&htlc.escrow), ESCROW);

    // Neither the claim nor the refund is valid yet
    let err = htlc.submit(&htlc.claim).unwrap_err();
    assert!(is_unsatisfied(&err), "{err:?}");
    let err = htlc.submit(&htlc.with_preimage(&[8; 32])).unwrap_err();
    assert!(is_unsatisfied(&err), "{err:?}");
    let err = htlc.submit(&htlc.refund).unwrap_err();
    assert!(is_unsatisfied(&err), "{err:?}");
    let err = htlc.mine(&htlc.refund).unwrap_err();
    assert!(is_unsatisfied_in_block(&err), "{err:?}");
    let err = htlc.mine(&htlc.claim).unwrap_err();
    assert!(matches!(
        err,
        InvalidBlock::Transaction {
            source: InvalidTransaction::Program(_),
            ..
        }
    ));

    // The payload is not signed, so Bob adds the preimage to the claim
    // that they signed together
    let claim = htlc.with_preimage(&htlc.preimage);
    assert_eq!(claim.txid(), htlc.claim.txid());
    htlc.submit(&claim).unwrap();
    htlc.mine(&claim).unwrap();
    assert_eq!(htlc.balance(&htlc.bob), LOCKED);
    assert_eq!(htlc.balance(&htlc.escrow), 0);

    // Alice knows the claim's txid, and finds the preimage in its payload
    let (_, tip) = htlc.test.tip().unwrap();
    let rotxn = htlc.test.chain.env().read_txn().unwrap();
    let body = htlc.test.chain.archive().get_body(&rotxn, tip).unwrap();
    drop(rotxn);
    let mined = body
        .transactions
        .iter()
        .find(|transaction| transaction.txid() == htlc.claim.txid())
        .unwrap();
    let [revealed] = &mined.payload[..] else {
        panic!("expected the preimage")
    };
    assert_eq!(<[u8; 32]>::from(Sha256::digest(revealed)), htlc.hash);

    // The refund can never spend the note
    htlc.test
        .mine_empty((htlc.timeout - htlc.next_height()) as usize);
    let err = htlc.submit(&htlc.refund).unwrap_err();
    assert!(is_double_spend(&err), "{err:?}");
    assert_eq!(htlc.balance(&htlc.alice), 100_000 - ESCROW - FEE);
}

/// Alice takes the escrow back once the timeout passes, and the refund
/// follows the height through reorgs
#[test]
fn htlc_refund() {
    let htlc = Htlc::new();
    while htlc.next_height() < htlc.timeout {
        let err = htlc.submit(&htlc.refund).unwrap_err();
        assert!(is_unsatisfied(&err), "{err:?}");
        let err = htlc.mine(&htlc.refund).unwrap_err();
        assert!(is_unsatisfied_in_block(&err), "{err:?}");
        htlc.test.mine_empty(1);
    }
    assert_eq!(htlc.next_height(), htlc.timeout);
    htlc.submit(&htlc.refund).unwrap();
    htlc.mine(&htlc.refund).unwrap();
    assert_eq!(htlc.balance(&htlc.alice), 100_000 - ESCROW - FEE + LOCKED);
    assert_eq!(htlc.balance(&htlc.escrow), 0);

    // Bob is too late, even with the preimage
    let err = htlc
        .submit(&htlc.with_preimage(&htlc.preimage))
        .unwrap_err();
    assert!(is_double_spend(&err), "{err:?}");

    // At the same height, the refund is valid again
    htlc.test.disconnect_tip();
    htlc.mine(&htlc.refund).unwrap();
    // One block earlier, it is not
    htlc.test.disconnect_tip();
    htlc.test.disconnect_tip();
    let err = htlc.mine(&htlc.refund).unwrap_err();
    assert!(is_unsatisfied_in_block(&err), "{err:?}");
    // and Bob can still claim then
    htlc.mine(&htlc.with_preimage(&htlc.preimage)).unwrap();
    assert_eq!(htlc.balance(&htlc.bob), LOCKED);
}

/// The escrow note cannot move without both signatures
#[test]
fn htlc_needs_both_signatures() {
    let htlc = Htlc::new();
    let unsigned = || {
        htlc.escrow
            .create_unsigned_transaction(
                rand::rng(),
                vec![htlc.note],
                Payment {
                    address: htlc.bob.get_new_address().unwrap(),
                    value: Amount::from_grains(LOCKED),
                },
                Amount::from_grains(FEE),
                Vec::new(),
            )
            .unwrap()
    };
    let mut transaction = unsigned();
    let [request] = &transaction.signing_requests()[..] else {
        panic!("expected the escrow spend")
    };
    // A signature by one party's share alone
    let alone = TwoOfTwo {
        shares: [htlc.key.shares[0].clone(), htlc.key.shares[0].clone()],
        public: htlc.key.public.clone(),
    };
    let message = transaction.txid().0;
    let randomizer = Randomizer::deserialize(&request.alpha).unwrap();
    let (nonces, commitments) =
        round1::commit(alone.shares[0].signing_share(), &mut OsRng);
    let package = SigningPackage::new(
        [(*alone.shares[0].identifier(), commitments)].into(),
        &message,
    );
    let share =
        rerandomized::sign(&package, &nonces, &alone.shares[0], randomizer);
    // FROST refuses to sign with fewer than 2 signers
    assert!(share.is_err());
    assert!(matches!(
        transaction.apply_signature(request.action, [0; 64]),
        Err(ExternalSigningError::Signature(_))
    ));
    assert!(matches!(
        transaction.finish(rand::rng()),
        Err(ExternalSigningError::Unsigned)
    ));
    // Both of them
    let mut transaction = unsigned();
    htlc.key.sign(&mut transaction);
    let transaction = htlc
        .escrow
        .finish_unsigned_transaction(rand::rng(), transaction)
        .unwrap();
    htlc.submit(&transaction).unwrap();
    htlc.mine(&transaction).unwrap();
    assert_eq!(htlc.balance(&htlc.bob), LOCKED);
}

/// Relay accepts programs and payloads up to the size of an HTLC, and
/// refuses reserved opcodes, which consensus accepts
#[test]
fn htlc_relay_policy() {
    let htlc = Htlc::new();
    let with_program = |program: Vec<u8>, payload: Vec<Vec<u8>>| {
        let signed =
            presign(&htlc.escrow, &htlc.key, htlc.note, &htlc.bob, program);
        Transaction {
            payload,
            ..htlc
                .escrow
                .finish_unsigned_transaction(rand::rng(), signed)
                .unwrap()
        }
    };
    let rejected = |transaction: &Transaction| match htlc.submit(transaction) {
        Err(SubmitTransactionError::Rejected(rejected)) => rejected,
        res => panic!("{res:?}"),
    };
    htlc.test
        .mine_empty((htlc.timeout - htlc.next_height()) as usize);

    // Larger than an HTLC, although valid
    let full = program::htlc(&htlc.hash, htlc.timeout);
    assert_eq!(full.len(), MAX_STANDARD_PROGRAM_SIZE);
    let mut larger = full.clone();
    larger.extend([program::OP_DUP, program::OP_DROP]);
    let larger = with_program(larger, vec![htlc.preimage.to_vec()]);
    assert!(matches!(
        rejected(&larger),
        Rejected::ProgramSize { size: 46 }
    ));

    // The timelock satisfies the HTLC, which leaves the payload malleable.
    // Relay keeps it from growing.
    let malleated = with_program(full.clone(), vec![vec![0; 33]]);
    assert!(matches!(rejected(&malleated), Rejected::PayloadSize));

    // Reserved for soft forks: valid, but not relayed
    let reserved = with_program(vec![0xff], Vec::new());
    assert!(matches!(rejected(&reserved), Rejected::ReservedOpcode));
    htlc.mine(&reserved).unwrap();
    assert_eq!(htlc.balance(&htlc.bob), LOCKED);
    htlc.test.disconnect_tip();

    // A full HTLC is relayed
    let standard = with_program(full, vec![htlc.preimage.to_vec()]);
    htlc.submit(&standard).unwrap();
    htlc.mine(&standard).unwrap();
    assert_eq!(htlc.balance(&htlc.bob), LOCKED);
}
