use serde::{Deserialize, Serialize};
use utoipa::ToSchema;

use crate::Amount;

/// Wallet balance. All coins are shielded.
#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize, ToSchema,
)]
pub struct Balance {
    #[serde(rename = "total_grains")]
    #[schema(value_type = u64)]
    pub total: Amount,
    /// Amount that can be spent now
    #[serde(rename = "available_grains")]
    #[schema(value_type = u64)]
    pub available: Amount,
}

/// A scruple output that deposits to this chain, or proposes a bundle.
/// Scruple miners sweep it into the drivechain once it is announced.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema)]
pub struct ScrupleOutput {
    /// Pay this scruple address
    pub address: String,
    /// Tagged keys that the address commits to. They are needed in order to
    /// announce the output, and are public.
    pub fake_keys: Vec<String>,
}
