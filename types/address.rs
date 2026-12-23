use std::str::FromStr;

use bytemuck::TransparentWrapper;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_with::{DeserializeAs, SerializeAs};
use thiserror::Error;
use utoipa::ToSchema;

#[derive(Debug, Error)]
#[error("Wrong Bech32 HRP. Expected {expected} but decoded {decoded}")]
pub struct WrongHrpError {
    expected: bech32::Hrp,
    decoded: bech32::Hrp,
}

#[derive(Debug, Error)]
pub enum Bech32mDecodeError {
    #[error(transparent)]
    Bech32m(#[from] bech32::DecodeError),
    #[error("Invalid bytes: `{}`", const_hex::encode(.bytes))]
    InvalidBytes { bytes: [u8; 43] },
    #[error(transparent)]
    WrongHrp(#[from] Box<WrongHrpError>),
    #[error("Wrong decoded byte length. Must decode to 43 bytes of data.")]
    WrongSize,
    #[error("Wrong Bech32 variant. Only Bech32m is accepted.")]
    WrongVariant,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, ToSchema, TransparentWrapper)]
#[repr(transparent)]
#[schema(value_type = String)]
pub struct ShieldedAddress(pub orchard::Address);

impl ShieldedAddress {
    const BECH32M_HRP: bech32::Hrp = bech32::Hrp::parse_unchecked("t-shld");

    /// Encode to Bech32m format
    pub fn bech32m_encode(&self) -> String {
        bech32::encode::<bech32::Bech32m>(
            Self::BECH32M_HRP,
            &self.0.to_raw_address_bytes(),
        )
        .expect("Bech32m Encoding should not fail")
    }

    /// Decode from Bech32m format
    pub fn bech32m_decode(s: &str) -> Result<Self, Bech32mDecodeError> {
        let (hrp, data) = bech32::decode(s)?;
        if hrp != Self::BECH32M_HRP {
            let err = WrongHrpError {
                expected: Self::BECH32M_HRP,
                decoded: hrp,
            };
            return Err(Box::new(err).into());
        }
        let Ok(bytes) = <[u8; 43]>::try_from(data) else {
            return Err(Bech32mDecodeError::WrongSize);
        };
        let res = match orchard::Address::from_raw_address_bytes(&bytes)
            .into_option()
        {
            Some(addr) => Self(addr),
            None => return Err(Bech32mDecodeError::InvalidBytes { bytes }),
        };
        if s != res.bech32m_encode() {
            return Err(Bech32mDecodeError::WrongVariant);
        }
        Ok(res)
    }
}

impl std::fmt::Display for ShieldedAddress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.bech32m_encode().fmt(f)
    }
}

impl std::hash::Hash for ShieldedAddress {
    fn hash<H>(&self, state: &mut H)
    where
        H: std::hash::Hasher,
    {
        self.0.to_raw_address_bytes().hash(state)
    }
}

impl<'de> Deserialize<'de> for ShieldedAddress {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error("invalid address (`{}`)", const_hex::encode(.0))]
        #[repr(transparent)]
        struct InvalidAddress([u8; 43]);

        if deserializer.is_human_readable() {
            let s = String::deserialize(deserializer)?;
            Self::bech32m_decode(&s).map_err(|err| {
                let err_msg = format!("{:+}", errors::fmt(&err));
                <D::Error as serde::de::Error>::custom(err_msg)
            })
        } else {
            let bytes: [u8; 43] =
                serde_with::Bytes::deserialize_as(deserializer)?;
            match orchard::Address::from_raw_address_bytes(&bytes).into_option()
            {
                Some(addr) => Ok(Self(addr)),
                None => {
                    let err = InvalidAddress(bytes);
                    Err(<D::Error as serde::de::Error>::custom(err))
                }
            }
        }
    }
}

impl FromStr for ShieldedAddress {
    type Err = Bech32mDecodeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::bech32m_decode(s)
    }
}

impl Serialize for ShieldedAddress {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if serializer.is_human_readable() {
            Serialize::serialize(&self.bech32m_encode(), serializer)
        } else {
            let bytes: [u8; 43] = self.0.to_raw_address_bytes();
            serde_with::Bytes::serialize_as(&bytes, serializer)
        }
    }
}
