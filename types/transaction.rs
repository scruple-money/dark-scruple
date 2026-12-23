//! Transactions.
//!
//! Every transaction is an Orchard bundle: it spends shielded notes and
//! creates shielded notes. The only thing a transaction can reveal besides
//! its fee is a [`Withdrawal`].

use borsh::BorshSerialize;
use educe::Educe;
use serde::{Deserialize, Serialize};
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
}

pub type MissingOrchardAuthorization = Transaction<
    orchard::InProgress<orchard::BundleProof, orchard::Unauthorized>,
>;

impl<Auth> Transaction<Auth>
where
    Auth: BundleAuthorization,
{
    /// Hash of everything except proofs and signatures.
    /// This is also the message that the bundle's signatures sign.
    pub fn txid(&self) -> Txid {
        const DOMAIN: &[u8] = b"thunder-orchard-tx-v1";
        let Self {
            orchard_bundle,
            withdrawal,
        } = self;
        hashes::hash(&(
            DOMAIN,
            orchard::BorshSerializeWithoutAuth::wrap_ref(orchard_bundle),
            withdrawal,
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
        const DOMAIN: &[u8] = b"thunder-orchard-wtx-v1";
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
        } = self;
        Ok(Transaction {
            orchard_bundle: orchard_bundle.create_proof(rng)?,
            withdrawal,
        })
    }
}
