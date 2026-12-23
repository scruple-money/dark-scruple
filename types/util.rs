//! Utility types and functions for this crate

/// Serde adapters
pub(crate) mod serde {
    /// (de)serialize as hex strings for human-readable forms like json,
    /// and default serialization for non human-readable formats like bincode
    pub mod hexstr_human_readable {
        use const_hex::{FromHex, ToHexExt};
        use serde::{Deserialize, Deserializer, Serialize, Serializer};

        pub fn serialize<S, T>(
            data: T,
            serializer: S,
        ) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
            T: Serialize + ToHexExt,
        {
            if serializer.is_human_readable() {
                data.encode_hex().serialize(serializer)
            } else {
                data.serialize(serializer)
            }
        }

        pub fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
        where
            D: Deserializer<'de>,
            T: Deserialize<'de> + FromHex,
            <T as FromHex>::Error: std::fmt::Display,
        {
            if deserializer.is_human_readable() {
                const_hex::serde::deserialize(deserializer)
            } else {
                T::deserialize(deserializer)
            }
        }
    }
}
