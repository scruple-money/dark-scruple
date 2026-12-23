//! What this chain reads out of scruple (its main chain) blocks: deposits
//! into our drivechain slot, and peg-outs paid by the drivechain treasury.

use std::str::FromStr;

use borsh::{BorshDeserialize, BorshSerialize};
use bytemuck::TransparentWrapper as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use thiserror::Error;
use utoipa::ToSchema;

use crate::{
    Amount,
    hashes::{Hash, MainBlockHash, PendingWithdrawalId, Txid, hash},
    orchard::Note,
    transaction::Withdrawal,
};

/// A scruple address, without the network that it belongs to
#[derive(
    BorshDeserialize,
    BorshSerialize,
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
)]
pub struct ScrupleAddress {
    pub version: u8,
    pub hash: Hash,
}

impl ScrupleAddress {
    /// Format as a checksummed address of the specified network
    pub fn format_for_network(
        &self,
        network: scruple::params::Network,
    ) -> String {
        scruple::crypto::format_address_bech32m(
            network,
            self.version,
            &self.hash,
        )
    }

    /// Whether scruple supports the address version
    pub fn is_supported(&self) -> bool {
        scruple::params::is_supported_addr_version(self.version)
    }
}

impl std::fmt::Display for ScrupleAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(&scruple::crypto::format_address(self.version, &self.hash))
    }
}

impl utoipa::PartialSchema for ScrupleAddress {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        utoipa::openapi::Object::with_type(utoipa::openapi::Type::String).into()
    }
}

impl ToSchema for ScrupleAddress {}

#[derive(Clone, Debug, Error)]
#[error("invalid scruple address: {0}")]
#[repr(transparent)]
pub struct ParseScrupleAddressError(String);

impl FromStr for ScrupleAddress {
    type Err = ParseScrupleAddressError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (version, hash) = scruple::crypto::parse_address(s)
            .map_err(ParseScrupleAddressError)?;
        Ok(Self { version, hash })
    }
}

impl<'de> Deserialize<'de> for ScrupleAddress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        if deserializer.is_human_readable() {
            <String as Deserialize>::deserialize(deserializer)?
                .parse()
                .map_err(<D::Error as serde::de::Error>::custom)
        } else {
            let (version, hash) =
                <(u8, Hash) as Deserialize>::deserialize(deserializer)?;
            Ok(Self { version, hash })
        }
    }
}

impl Serialize for ScrupleAddress {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if serializer.is_human_readable() {
            serializer.collect_str(self)
        } else {
            Serialize::serialize(&(self.version, self.hash), serializer)
        }
    }
}

/// The destination of a deposit: the 32 bytes that a scruple deposit key
/// (`DC_D`) carries. It is the `pk_d` of an Orchard address that uses the
/// fixed diversifier [`DepositAddress::DIVERSIFIER`].
///
/// Scruple can only carry 32 bytes, so the diversifier cannot vary. A wallet
/// that wants unlinkable deposit addresses must use a different key for each.
#[derive(
    BorshDeserialize,
    BorshSerialize,
    Clone,
    Copy,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    ToSchema,
)]
#[repr(transparent)]
#[schema(value_type = String)]
pub struct DepositAddress(pub Hash);

impl DepositAddress {
    pub const DIVERSIFIER: [u8; 11] = [0; 11];

    /// The deposit address for a full viewing key
    pub fn from_fvk(fvk: &crate::orchard::FullViewingKey) -> Self {
        let diversifier =
            ::orchard::keys::Diversifier::from_bytes(Self::DIVERSIFIER);
        let raw = fvk
            .address(diversifier, crate::orchard::Scope::External)
            .to_raw_address_bytes();
        let mut pk_d = [0; 32];
        pk_d.copy_from_slice(&raw[11..]);
        Self(pk_d)
    }

    /// The Orchard address that deposits are paid to.
    /// `None` if this is not a valid `pk_d`.
    pub fn shielded_address(&self) -> Option<crate::orchard::Address> {
        let mut raw = [0; 43];
        raw[..11].copy_from_slice(&Self::DIVERSIFIER);
        raw[11..].copy_from_slice(&self.0);
        ::orchard::Address::from_raw_address_bytes(&raw)
            .into_option()
            .map(crate::orchard::Address::wrap)
    }
}

impl std::fmt::Display for DepositAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.pad(&const_hex::encode(self.0))
    }
}

impl std::fmt::Debug for DepositAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl FromStr for DepositAddress {
    type Err = const_hex::FromHexError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        const_hex::FromHex::from_hex(s).map(Self)
    }
}

impl<'de> Deserialize<'de> for DepositAddress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        crate::util::serde::hexstr_human_readable::deserialize(deserializer)
            .map(Self)
    }
}

impl Serialize for DepositAddress {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        crate::util::serde::hexstr_human_readable::serialize(self.0, serializer)
    }
}

/// A deposit that was swept into our slot by a scruple block
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Deposit {
    pub address: DepositAddress,
    pub value: Amount,
}

impl Deposit {
    /// The shielded note that a deposit creates. Everyone derives the same
    /// note, so it needs neither a transaction nor a proof.
    ///
    /// `main_block` and `index` (the deposit's position among the block's
    /// deposits) make `rho` unique, as Orchard requires of every note.
    ///
    /// The deposit itself is public on scruple, but only the holder of the
    /// address' key can compute the note's nullifier. When the note is spent
    /// is therefore not visible, as for any other note.
    ///
    /// `None` if the destination is not a valid address. Such a deposit
    /// cannot be credited to anyone.
    pub fn note(&self, main_block: MainBlockHash, index: u32) -> Option<Note> {
        const RHO_DOMAIN: &[u8] = b"thunder-orchard-deposit-rho-v1";
        const RSEED_DOMAIN: &[u8] = b"thunder-orchard-deposit-rseed-v1";
        let recipient = self.address.shielded_address()?;
        let rho = {
            let mut bytes = hash(&(RHO_DOMAIN, main_block, index));
            // Every 254-bit little-endian integer is a canonical encoding
            bytes[31] &= 0x3f;
            ::orchard::note::Rho::from_bytes(&bytes)
                .into_option()
                .expect("254-bit integers are valid field elements")
        };
        // Almost every seed is valid
        (0u32..).find_map(|counter| {
            let bytes = hash(&(RSEED_DOMAIN, main_block, index, counter));
            let rseed = ::orchard::note::RandomSeed::from_bytes(bytes, &rho)
                .into_option()?;
            ::orchard::Note::from_parts(
                *crate::orchard::Address::peel_ref(&recipient),
                ::orchard::value::NoteValue::from_raw(self.value.to_grains()),
                rho,
                rseed,
                crate::orchard::BUNDLE_VERSION.note_version(),
            )
            .into_option()
            .map(Note::wrap)
        })
    }
}

/// An output of a drivechain treasury transaction. The treasury also pays
/// other slots, bonds, and itself; only payouts that match a pending
/// withdrawal matter here.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Payout {
    pub receiver: ScrupleAddress,
    pub value: Amount,
}

/// A scruple block, reduced to what matters to this chain
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct MainBlock {
    pub height: u64,
    pub prev_hash: MainBlockHash,
    pub timestamp: u64,
    pub deposits: Vec<Deposit>,
    pub payouts: Vec<Payout>,
}

/// A withdrawal that was burned here, but not yet paid by scruple
#[derive(
    Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize, ToSchema,
)]
pub struct PendingWithdrawal {
    pub txid: Txid,
    /// Height of the block that includes the withdrawal
    pub height: u32,
    pub withdrawal: Withdrawal,
}

impl PendingWithdrawal {
    pub fn id(&self) -> PendingWithdrawalId {
        self.txid.0.into()
    }
}

#[cfg(test)]
mod tests {
    use bytemuck::TransparentWrapper as _;

    use super::{Deposit, DepositAddress};
    use crate::{
        Amount, MainBlockHash,
        orchard::{Address, FullViewingKey, SpendingKey},
    };

    fn fvk() -> FullViewingKey {
        let sk = SpendingKey::from_bytes([7; 32]).unwrap();
        FullViewingKey::from(&sk)
    }

    #[test]
    fn deposit_notes_are_deterministic_and_unique() {
        let fvk = fvk();
        let deposit = Deposit {
            address: DepositAddress::from_fvk(&fvk),
            value: Amount::from_grains(12_345),
        };
        let main_block = MainBlockHash([1; 32]);
        let note = deposit.note(main_block, 0).unwrap();
        assert_eq!(note.value(), deposit.value);
        assert_eq!(
            Address::wrap(*Address::peel_ref(&note.recipient())),
            deposit.address.shielded_address().unwrap()
        );
        // The recipient's key owns the note
        assert!(
            fvk.scope_for_address(Address::peel_ref(&note.recipient()))
                .is_some()
        );
        let nullifier = note.nullifier(&fvk);
        assert_eq!(
            deposit.note(main_block, 0).unwrap().nullifier(&fvk),
            nullifier
        );
        for other in [
            deposit.note(main_block, 1).unwrap(),
            deposit.note(MainBlockHash([2; 32]), 0).unwrap(),
        ] {
            assert_ne!(other.nullifier(&fvk), nullifier);
        }
    }

    #[test]
    fn deposits_to_invalid_addresses_have_no_note() {
        let deposit = Deposit {
            address: DepositAddress([0xff; 32]),
            value: Amount::from_grains(1),
        };
        assert!(deposit.note(MainBlockHash([1; 32]), 0).is_none());
        // The identity is not a valid `pk_d`
        let deposit = Deposit {
            address: DepositAddress([0; 32]),
            ..deposit
        };
        assert!(deposit.note(MainBlockHash([1; 32]), 0).is_none());
    }
}
