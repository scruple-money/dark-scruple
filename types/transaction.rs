//! Transactions.
//!
//! Every transaction is an Orchard bundle: it spends shielded notes and
//! creates shielded notes. The only things a transaction can reveal besides
//! its fee are a [`Withdrawal`] and a [program](crate::program).

use borsh::BorshSerialize;
use educe::Educe;
use serde::{Deserialize, Serialize};
use serde_with::{IfIsHumanReadable, hex::Hex, serde_as};
use utoipa::ToSchema;

use crate::{
    Amount, ScrupleAddress, error,
    hashes::{self, Hash, Txid},
    orchard::{self, BundleAuthorization},
};

/// The smallest payout that a withdrawal may have; scruple does not pay less
pub const MIN_WITHDRAWAL_PAYOUT: Amount =
    Amount::from_grains(scruple::params::DUST_FLOOR);

/// A withdrawal to scruple. The payout leaves the shielded pool and is burned.
/// It is paid to the receiver by a drivechain peg-out bundle.
#[derive(
    BorshSerialize,
    Clone,
    Copy,
    Debug,
    Deserialize,
    Eq,
    Hash,
    PartialEq,
    Serialize,
    ToSchema,
)]
pub struct Withdrawal {
    /// Scruple address that is paid
    #[schema(value_type = String)]
    pub receiver: ScrupleAddress,
    /// Amount (grains) that is burned here, and paid by scruple
    #[serde(rename = "payout_grains")]
    #[schema(value_type = u64)]
    pub payout: Amount,
}

#[serde_as]
#[derive(BorshSerialize, Debug, Deserialize, Educe, Serialize, ToSchema)]
#[educe(Clone(bound(orchard::Bundle<Auth>: Clone)))]
#[serde(bound(
    deserialize = "orchard::Bundle<Auth>: Deserialize<'de>",
    serialize = "orchard::Bundle<Auth>: Serialize",
))]
#[schema(bound = "")]
pub struct Transaction<Auth = orchard::Authorized>
where
    Auth: BundleAuthorization,
{
    #[borsh(bound(serialize = "orchard::Bundle<Auth>: BorshSerialize"))]
    #[schema(value_type = Object)]
    pub orchard_bundle: orchard::Bundle<Auth>,
    pub withdrawal: Option<Withdrawal>,
    /// Condition that the transaction must meet, covered by its signatures.
    /// Empty for none.
    #[serde_as(as = "IfIsHumanReadable<Hex>")]
    #[schema(value_type = String)]
    pub program: Vec<u8>,
    /// Pushed onto the stack before `program` runs. Not covered by the
    /// signatures, so that it can reveal what was not known when signing.
    #[serde_as(as = "Vec<IfIsHumanReadable<Hex>>")]
    #[schema(value_type = Vec<String>)]
    pub payload: Vec<Vec<u8>>,
}

pub type MissingOrchardAuthorization = Transaction<
    orchard::InProgress<orchard::BundleProof, orchard::Unauthorized>,
>;

impl<Auth> Transaction<Auth>
where
    Auth: BundleAuthorization,
{
    /// Hash of everything except proofs, signatures and the payload.
    /// This is also the message that the bundle's signatures sign.
    pub fn txid(&self) -> Txid {
        const DOMAIN: &[u8] = b"dark-scruple-tx-v1";
        let Self {
            orchard_bundle,
            withdrawal,
            program,
            payload: _,
        } = self;
        hashes::hash(&(
            DOMAIN,
            orchard::BorshSerializeWithoutAuth::wrap_ref(orchard_bundle),
            withdrawal,
            program,
        ))
        .into()
    }

    /// Value that leaves the shielded pool and is not paid out on scruple.
    pub fn get_fee(&self) -> Result<Amount, error::ComputeFee> {
        let value_balance = self.orchard_bundle.value_balance();
        let payout = self
            .withdrawal
            .map_or(Amount::ZERO, |withdrawal| withdrawal.payout);
        u64::try_from(value_balance)
            .ok()
            .and_then(|balance| {
                Amount::from_grains(balance).checked_sub(payout)
            })
            .ok_or(error::ComputeFee {
                value_balance,
                payout,
            })
    }
}

impl Transaction {
    /// Hash of the whole transaction, including proofs and signatures.
    pub fn compute_authorized_hash(&self) -> Hash {
        const DOMAIN: &[u8] = b"dark-scruple-wtx-v1";
        hashes::hash(&(DOMAIN, self))
    }

    /// Canonical encoding as bytes. The canonical encoding is used for
    /// hashing and size limits, but other encodings may be used at eg.
    /// networking, rpc levels.
    pub fn canonical_size(&self) -> borsh::io::Result<usize> {
        borsh::object_length(self)
    }
}

impl<S> Transaction<orchard::InProgress<orchard::Unproven, S>>
where
    S: orchard::InProgressSignatures,
{
    pub fn create_proof<R>(
        self,
        rng: R,
    ) -> Result<
        Transaction<orchard::InProgress<orchard::BundleProof, S>>,
        orchard::BuildError,
    >
    where
        R: orchard::CryptoRng,
    {
        let Self {
            orchard_bundle,
            withdrawal,
            program,
            payload,
        } = self;
        Ok(Transaction {
            orchard_bundle: orchard_bundle.create_proof(rng)?,
            withdrawal,
            program,
            payload,
        })
    }
}

/// A transaction whose spends are signed elsewhere, such as by FROST signers.
///
/// Its spends may be signed before the notes that they spend are mined, if
/// its anchor is deferred: the anchor and the Merkle paths are set after the
/// signatures, by [`Self::set_witnesses`], and the proof is created by
/// [`Self::finish`]. Until then, it holds the secrets that the proof needs.
#[derive(Debug)]
pub struct UnsignedTransaction {
    orchard_bundle: orchard::ExternallySigned,
    withdrawal: Option<Withdrawal>,
    program: Vec<u8>,
    txid: Txid,
}

impl UnsignedTransaction {
    /// Signs the dummy spends
    pub fn new<R>(
        mut orchard_bundle: orchard::ExternallySigned,
        withdrawal: Option<Withdrawal>,
        program: Vec<u8>,
        rng: R,
    ) -> Result<Self, orchard::ExternalSigningError>
    where
        R: orchard::CryptoRng,
    {
        let effects = Transaction {
            orchard_bundle: orchard_bundle.effects()?,
            withdrawal,
            program,
            payload: Vec::new(),
        };
        let txid = effects.txid();
        orchard_bundle.prepare(txid.0, rng)?;
        Ok(Self {
            orchard_bundle,
            withdrawal,
            program: effects.program,
            txid,
        })
    }

    /// Also what the spends must sign
    pub fn txid(&self) -> Txid {
        self.txid
    }

    /// Spends that still need a signature of [`Self::txid`]
    pub fn signing_requests(&self) -> Vec<orchard::SigningRequest> {
        self.orchard_bundle.signing_requests()
    }

    /// Add the signature of the spend at `action`, if it is valid
    pub fn apply_signature(
        &mut self,
        action: usize,
        signature: [u8; 64],
    ) -> Result<(), orchard::ExternalSigningError> {
        self.orchard_bundle
            .apply_signature(action, self.txid.0, signature)
    }

    /// Spends whose Merkle paths are unset: the positions of their actions,
    /// and the nullifiers of the notes that they spend
    pub fn unwitnessed_spends(&self) -> Vec<(usize, orchard::Nullifier)> {
        self.orchard_bundle.unwitnessed_spends()
    }

    /// Set the deferred anchor, and the Merkle paths of the spends under it.
    /// The txid stays the same.
    pub fn set_witnesses(
        &mut self,
        anchor: orchard::Anchor,
        witnesses: Vec<(usize, orchard::MerklePath)>,
    ) -> Result<(), orchard::ExternalSigningError> {
        self.orchard_bundle.set_witnesses(anchor, witnesses)
    }

    /// The signed transaction, with an empty payload. Creates the proof,
    /// which takes a while.
    pub fn finish<R>(
        self,
        rng: R,
    ) -> Result<Transaction, orchard::ExternalSigningError>
    where
        R: orchard::CryptoRng,
    {
        let Self {
            orchard_bundle,
            withdrawal,
            program,
            txid,
        } = self;
        let transaction = Transaction {
            orchard_bundle: orchard_bundle.finish(txid.0, rng)?,
            withdrawal,
            program,
            payload: Vec::new(),
        };
        debug_assert_eq!(transaction.txid(), txid);
        Ok(transaction)
    }
}
