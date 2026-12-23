use error_fatality::{Fatality, Split};
use thiserror::Error;

use crate::Amount;

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
#[error("Amount overflow")]
pub struct AmountOverflow;

/// Non-fatal variants indicate tx rejection reason
#[derive(Debug, Error, Fatality, Split)]
pub enum Authorization {
    #[error("Orchard bundle proof verification error")]
    #[fatal(false)]
    OrchardProof(#[from] crate::orchard::BundleProofVerificationError),
    #[error("Orchard signature verification error")]
    #[fatal(false)]
    OrchardSignature(#[from] crate::orchard::SignatureVerificationError),
}

#[derive(Clone, Copy, Debug, Error)]
#[error(
    "underfunded; {value_balance} grains leave the shielded pool, \
     but {} grains are withdrawn",
    .payout.to_grains()
)]
pub struct ComputeFee {
    /// Net value (grains) that leaves the shielded pool
    pub value_balance: i64,
    pub payout: Amount,
}

#[derive(Debug, Error)]
pub enum ParsePeerAddress {
    #[error("missing port")]
    MissingPort,
    #[error(transparent)]
    Parse(#[from] url::ParseError),
}
