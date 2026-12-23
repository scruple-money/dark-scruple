use std::str::FromStr;

use blake3::Hasher;
use borsh::{BorshDeserialize, BorshSerialize};
use const_hex::FromHex;
use serde::{Deserialize, Serialize};

use crate::util::serde::hexstr_human_readable;

const BLAKE3_LENGTH: usize = 32;

pub type Hash = [u8; BLAKE3_LENGTH];

macro_rules! new_hash_wrapper {
    ($vis:vis $ident:ident) => {
        #[derive(
            BorshSerialize,
            BorshDeserialize,
            Clone,
            Copy,
            Default,
            Deserialize,
            Eq,
            Hash,
            Ord,
            PartialEq,
            PartialOrd,
            Serialize,
        )]
        #[repr(transparent)]
        #[serde(transparent)]
        $vis struct $ident(#[serde(with = "hexstr_human_readable")] pub Hash);

        impl From<Hash> for $ident {
            fn from(inner: Hash) -> Self {
                Self(inner)
            }
        }

        impl From< $ident > for Hash {
            fn from(wrapped: $ident) -> Self {
                wrapped.0
            }
        }

        impl<'a> From<&'a $ident> for &'a Hash {
            fn from(wrapped: &'a $ident) -> Self {
                &wrapped.0
            }
        }

        impl FromStr for $ident {
            type Err = const_hex::FromHexError;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                Hash::from_hex(s).map(Self)
            }
        }

        impl std::fmt::Debug for $ident {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result
            {
                write!(f, "{}", const_hex::encode(self.0))
            }
        }

        impl std::fmt::Display for $ident {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result
            {
                write!(f, "{}", const_hex::encode(self.0))
            }
        }

        impl utoipa::PartialSchema for $ident {
            fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
                let obj =
                    utoipa::openapi::Object::with_type(utoipa::openapi::Type::String);
                utoipa::openapi::RefOr::T(utoipa::openapi::Schema::Object(obj))
            }
        }

        impl utoipa::ToSchema for $ident {
            fn name() -> std::borrow::Cow<'static, str> {
                std::borrow::Cow::Borrowed(stringify!($ident))
            }
        }
    }
}

// Covers the proof of work, and therefore identifies a mined block
new_hash_wrapper!(pub BlockHash);
// Does not cover the proof of work: this is what miners commit to
new_hash_wrapper!(pub HeaderHash);
new_hash_wrapper!(pub MerkleRoot);
new_hash_wrapper!(pub MainBlockHash);
new_hash_wrapper!(pub PendingWithdrawalId);
new_hash_wrapper!(pub Txid);

impl Txid {
    pub fn as_slice(&self) -> &[u8] {
        self.0.as_slice()
    }
}

pub fn hash<T>(data: &T) -> Hash
where
    T: BorshSerialize,
{
    let mut hasher = Hasher::new();
    let () = borsh::to_writer(&mut hasher, data)
        .expect("failed to serialize with borsh to compute a hash");
    hasher.finalize().into()
}
