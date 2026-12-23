//! Amounts, in grains (scruple's base unit). Coins on this chain are pegged
//! 1:1 to scruple coins, so they share a unit.

use std::str::FromStr;

use borsh::{BorshDeserialize, BorshSerialize};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use utoipa::ToSchema;

/// Grains per whole coin
pub const GRAINS_PER_COIN: u64 = scruple::params::GRAINS_PER_SCRUPLE;

/// Ticker of the coin
pub const TICKER: &str = scruple::params::TICKER;

const DECIMALS: usize = 8;

/// A non-negative amount, in grains
#[derive(
    BorshDeserialize,
    BorshSerialize,
    Clone,
    Copy,
    Debug,
    Default,
    Deserialize,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    ToSchema,
)]
#[repr(transparent)]
#[serde(transparent)]
pub struct Amount(u64);

impl Amount {
    pub const ZERO: Self = Self(0);

    pub const fn from_grains(grains: u64) -> Self {
        Self(grains)
    }

    pub const fn to_grains(self) -> u64 {
        self.0
    }

    pub const fn checked_add(self, rhs: Self) -> Option<Self> {
        match self.0.checked_add(rhs.0) {
            Some(sum) => Some(Self(sum)),
            None => None,
        }
    }

    pub const fn checked_sub(self, rhs: Self) -> Option<Self> {
        match self.0.checked_sub(rhs.0) {
            Some(diff) => Some(Self(diff)),
            None => None,
        }
    }

    /// Sum amounts, returning `None` on overflow
    pub fn checked_sum<I>(amounts: I) -> Option<Self>
    where
        I: IntoIterator<Item = Self>,
    {
        amounts
            .into_iter()
            .try_fold(Self::ZERO, |sum, amount| sum.checked_add(amount))
    }
}

/// Formats as whole coins, without a unit
impl std::fmt::Display for Amount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let whole = self.0 / GRAINS_PER_COIN;
        let frac = self.0 % GRAINS_PER_COIN;
        if frac == 0 {
            return f.pad(&whole.to_string());
        }
        let frac = format!("{frac:0DECIMALS$}");
        f.pad(&format!("{whole}.{}", frac.trim_end_matches('0')))
    }
}

#[derive(Clone, Copy, Debug, Eq, Error, PartialEq)]
pub enum ParseAmountError {
    #[error("not a decimal number of coins")]
    Invalid,
    #[error("more than {DECIMALS} decimals")]
    TooPrecise,
    #[error("amount is too large")]
    TooLarge,
}

/// Parses a decimal number of whole coins
impl FromStr for Amount {
    type Err = ParseAmountError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        let (whole, frac) = s.split_once('.').unwrap_or((s, ""));
        let all_digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if (whole.is_empty() && frac.is_empty())
            || !all_digits(whole)
            || !all_digits(frac)
        {
            return Err(ParseAmountError::Invalid);
        }
        if frac.len() > DECIMALS {
            return Err(ParseAmountError::TooPrecise);
        }
        let parse = |s: &str| match s {
            "" => Ok(0u64),
            s => s.parse().map_err(|_| ParseAmountError::TooLarge),
        };
        let whole = parse(whole)?;
        let frac = parse(&format!("{frac:0<DECIMALS$}"))?;
        whole
            .checked_mul(GRAINS_PER_COIN)
            .and_then(|grains| grains.checked_add(frac))
            .map(Self)
            .ok_or(ParseAmountError::TooLarge)
    }
}

#[cfg(test)]
mod tests {
    use super::{Amount, ParseAmountError};

    #[test]
    fn display_and_parse_round_trip() {
        for (grains, s) in [
            (0, "0"),
            (1, "0.00000001"),
            (150_000_000, "1.5"),
            (300_000_000, "3"),
        ] {
            let amount = Amount::from_grains(grains);
            assert_eq!(amount.to_string(), s);
            assert_eq!(s.parse(), Ok(amount));
        }
        assert_eq!(".5".parse(), Ok(Amount::from_grains(50_000_000)));
        for bad in ["", ".", "-1", "+1", "1e3", "1.2.3"] {
            assert_eq!(bad.parse::<Amount>(), Err(ParseAmountError::Invalid));
        }
        assert_eq!(
            "0.000000001".parse::<Amount>(),
            Err(ParseAmountError::TooPrecise)
        );
        assert_eq!(
            "184467440738".parse::<Amount>(),
            Err(ParseAmountError::TooLarge)
        );
    }
}
