//! Creating and verifying proofs and signatures

use rayon::iter::{IntoParallelRefIterator as _, ParallelIterator as _};

pub use rand::rand_core;

use crate::{
    Block, Coinbase, Transaction, error,
    hashes::{BlockHash, Hash},
    orchard,
    transaction::MissingOrchardAuthorization,
};

pub type Error = error::Authorization;

/// Verify a bundle's proof, and that its signatures sign `sighash`
fn verify_bundle(
    bundle: &orchard::Bundle<orchard::Authorized>,
    sighash: &Hash,
) -> Result<(), Error> {
    // The binding signature proves that the value balance is correct
    let () = bundle
        .binding_validating_key()
        .verify(sighash, bundle.authorization().binding_signature())?;
    let () = bundle.verify_spend_auth_signatures(sighash)?;
    let () = bundle.verify_proof()?;
    Ok(())
}

pub fn verify_transaction(transaction: &Transaction) -> Result<(), Error> {
    verify_bundle(&transaction.orchard_bundle, &transaction.txid().0)
}

pub fn verify_coinbase(
    height: u32,
    prev_side_hash: Option<BlockHash>,
    coinbase: &Coinbase,
) -> Result<(), Error> {
    match &coinbase.orchard_bundle {
        None => Ok(()),
        Some(bundle) => {
            let sighash = Coinbase::sighash(height, prev_side_hash, bundle);
            verify_bundle(bundle, &sighash)
        }
    }
}

/// Verify every proof and signature in a block
pub fn verify_block(block: &Block) -> Result<(), Error> {
    let Block {
        header,
        aux_proof: _,
        body,
    } = block;
    // Building the key uses rayon. If a worker built it, it could steal
    // another verification while it waits, which would wait for the key on
    // the same thread, and deadlock.
    std::sync::LazyLock::force(&orchard::VERIFYING_KEY);
    let (coinbase, transactions) = rayon::join(
        || {
            verify_coinbase(
                header.height,
                header.prev_side_hash,
                &body.coinbase,
            )
        },
        || {
            body.transactions
                .par_iter()
                .try_for_each(verify_transaction)
        },
    );
    coinbase.and(transactions)
}

pub fn sign_transaction<R>(
    rng: R,
    signing_keys: &[orchard::SpendAuthorizingKey],
    transaction: MissingOrchardAuthorization,
) -> Result<Transaction, orchard::BuildError>
where
    R: rand_core::CryptoRng,
{
    let sighash: Hash = transaction.txid().0;
    let Transaction {
        orchard_bundle,
        withdrawal,
        program,
        payload,
    } = transaction;
    Ok(Transaction {
        orchard_bundle: orchard_bundle.apply_signatures(
            rng,
            sighash,
            signing_keys,
        )?,
        withdrawal,
        program,
        payload,
    })
}
