//! Orchard types

use std::{
    borrow::{Borrow, Cow},
    sync::LazyLock,
};

use borsh::BorshSerialize;
use bytemuck::{TransparentWrapper, TransparentWrapperAlloc as _};
use educe::Educe;
use incrementalmerkletree::{Position, frontier};
use nonempty::NonEmpty;
use orchard::{
    builder::BundleType,
    bundle::BundleVersion,
    keys::PreparedIncomingViewingKey,
    note_encryption::{COMPACT_NOTE_SIZE, ENC_CIPHERTEXT_SIZE, IronwoodDomain},
    primitives::redpallas::{self, Binding, SigType},
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_with::{
    Bytes, DeserializeAs, FromInto, IfIsHumanReadable, hex::Hex, serde_as,
};
use thiserror::Error;
use utoipa::ToSchema;
use zcash_note_encryption::{
    note_bytes::NoteBytesData, try_compact_note_decryption,
};

pub use orchard::{
    builder::{
        BuildError, BundleMetadata, InProgress, InProgressSignatures,
        OutputError, SpendError, Unauthorized, Unproven,
    },
    circuit::{ProvingKey, VerifyingKey},
    keys::{
        FullViewingKey, IncomingViewingKey, Scope, SpendAuthorizingKey,
        SpendingKey,
    },
    primitives::redpallas::SpendAuth,
    tree::{MerkleHashOrchard, MerklePath},
    value::{BalanceError, NoteValue},
};
pub use rand::rand_core::{self, CryptoRng};

use crate::Amount;
pub use crate::address::ShieldedAddress as Address;

/// Authorization of a bundle whose anchor is known
pub trait BundleAuthorization:
    orchard::bundle::Authorization<Anchor = orchard::Anchor>
{
}

impl<T> BundleAuthorization for T where
    T: orchard::bundle::Authorization<Anchor = orchard::Anchor>
{
}

/// The version of every bundle on this chain: the latest one that lets a
/// bundle pay other addresses.
pub const BUNDLE_VERSION: BundleVersion = BundleVersion::ironwood_v3();

#[cfg(feature = "shardtree")]
pub mod shardtree_db;
#[cfg(feature = "shardtree")]
pub use shardtree_db::{
    CreateShardTreeDbError, DbTxn as ShardTreeDbTxn, PositionWrapper,
    ShardTree, ShardTreeDb, ShardTreeError, ShardTreeStore,
    StoreError as ShardTreeStoreError,
};
mod util;

use util::{
    Borrowed, ComposeTryInto, Owned, OwnedVec, Ownership, SerializeBorrow,
    SliceOwnership, With,
};

/// Serde encoding for [`[u8; N]`]
type ByteArrayRepr<const N: usize> = SerializeBorrow<
    [u8; N],
    IfIsHumanReadable<With<ComposeTryInto<[u8; N], Hex>, Hex>, Bytes>,
>;

/// Serde encoding for [`Vec<u8>`]
type BytesRepr = SerializeBorrow<[u8], IfIsHumanReadable<Hex, Bytes>>;

#[serde_as]
#[derive(Clone, Debug, Deserialize, Serialize, TransparentWrapper)]
#[repr(transparent)]
pub struct Signature<T: SigType>(
    #[serde_as(as = "ComposeTryInto<[u8; 64], ByteArrayRepr<{64}>>")]
    redpallas::Signature<T>,
);

impl<T> BorshSerialize for Signature<T>
where
    T: SigType,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let bytes: [u8; 64] = (&self.0).into();
        BorshSerialize::serialize(&bytes, writer)
    }
}

fn borsh_serialize_nullifier<W>(
    nullifier: &orchard::note::Nullifier,
    writer: &mut W,
) -> borsh::io::Result<()>
where
    W: borsh::io::Write,
{
    let bytes: [u8; 32] = nullifier.to_bytes();
    BorshSerialize::serialize(&bytes, writer)
}

#[derive(
    BorshSerialize,
    Clone,
    Copy,
    Debug,
    Eq,
    Ord,
    PartialEq,
    PartialOrd,
    ToSchema,
    TransparentWrapper,
)]
#[repr(transparent)]
#[schema(value_type = String)]
pub struct Nullifier(
    #[borsh(serialize_with = "borsh_serialize_nullifier")]
    orchard::note::Nullifier,
);

impl std::fmt::Display for Nullifier {
    #[inline(always)]
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const_hex::encode(self.0.to_bytes()).fmt(f)
    }
}

impl From<orchard::note::Nullifier> for Nullifier {
    fn from(value: orchard::note::Nullifier) -> Self {
        Self(value)
    }
}

impl<'de> Deserialize<'de> for Nullifier {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error("invalid nullifier bytes ({})", const_hex::encode(.0))]
        #[repr(transparent)]
        struct InvalidNullifierBytes([u8; 32]);

        let bytes: [u8; 32] = if deserializer.is_human_readable() {
            const_hex::serde::deserialize(deserializer)?
        } else {
            <[u8; 32] as Deserialize>::deserialize(deserializer)?
        };
        match orchard::note::Nullifier::from_bytes(&bytes).into_option() {
            Some(nullifier) => Ok(nullifier.into()),
            None => {
                let err = InvalidNullifierBytes(bytes);
                Err(<D::Error as serde::de::Error>::custom(err))
            }
        }
    }
}

impl Serialize for Nullifier {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let bytes = self.0.to_bytes();
        if serializer.is_human_readable() {
            const_hex::serde::serialize(bytes, serializer)
        } else {
            <[u8; 32] as Serialize>::serialize(&bytes, serializer)
        }
    }
}

#[derive(Debug, Error)]
#[error("Error verifying signature")]
#[repr(transparent)]
pub struct SignatureVerificationError(#[from] reddsa::Error);

/// Borsh/Serde representation for [`VerificationKey`]
#[derive(Clone, Debug)]
struct VerificationKeyRepr<'a, T, O>(O::Value<redpallas::VerificationKey<T>>)
where
    T: SigType + 'a,
    O: Ownership<'a>;

impl<'a, T, O> BorshSerialize for VerificationKeyRepr<'a, T, O>
where
    T: SigType,
    O: Ownership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let bytes = <[u8; 32] as From<_>>::from(self.0.borrow());
        BorshSerialize::serialize(&bytes, writer)
    }
}

impl<'a, T> From<&'a redpallas::VerificationKey<T>>
    for VerificationKeyRepr<'a, T, Borrowed<'a>>
where
    T: SigType,
{
    fn from(vk: &'a redpallas::VerificationKey<T>) -> Self {
        Self(vk)
    }
}

impl<'de, T> Deserialize<'de> for VerificationKeyRepr<'_, T, Owned>
where
    T: SigType,
{
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let bytes: [u8; 32] = if deserializer.is_human_readable() {
            const_hex::serde::deserialize(deserializer)?
        } else {
            <[u8; 32] as Deserialize>::deserialize(deserializer)?
        };
        match redpallas::VerificationKey::try_from(bytes) {
            Ok(vk) => Ok(Self(vk)),
            Err(err) => Err(<D::Error as serde::de::Error>::custom(format!(
                "{:+}",
                errors::fmt(&err)
            ))),
        }
    }
}

impl<'a, T, O> Serialize for VerificationKeyRepr<'a, T, O>
where
    T: SigType,
    O: Ownership<'a>,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let bytes: [u8; 32] = self.0.borrow().into();
        if serializer.is_human_readable() {
            const_hex::serde::serialize(bytes, serializer)
        } else {
            <[u8; 32] as Serialize>::serialize(&bytes, serializer)
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
#[repr(transparent)]
#[serde(from = "VerificationKeyRepr<'_, T, Owned>")]
pub struct VerificationKey<T>(redpallas::VerificationKey<T>)
where
    T: SigType;

impl<T> VerificationKey<T>
where
    T: SigType,
{
    pub fn verify(
        &self,
        msg: &[u8],
        signature: &Signature<T>,
    ) -> Result<(), SignatureVerificationError> {
        self.0
            .verify(msg, Signature::peel_ref(signature))
            .map_err(SignatureVerificationError)
    }
}

impl<T> BorshSerialize for VerificationKey<T>
where
    T: SigType,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&VerificationKeyRepr::from(self), writer)
    }
}

impl<T> From<VerificationKeyRepr<'_, T, Owned>> for VerificationKey<T>
where
    T: SigType,
{
    fn from(repr: VerificationKeyRepr<'_, T, Owned>) -> Self {
        Self(repr.0)
    }
}

impl<'a, T> From<&'a VerificationKey<T>>
    for VerificationKeyRepr<'a, T, Borrowed<'a>>
where
    T: SigType,
{
    fn from(vk: &'a VerificationKey<T>) -> Self {
        Self(&vk.0)
    }
}

impl<T> Serialize for VerificationKey<T>
where
    T: SigType,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(&VerificationKeyRepr::from(self), serializer)
    }
}

fn borsh_serialize_extracted_note_commitment<W>(
    cmx: &orchard::note::ExtractedNoteCommitment,
    writer: &mut W,
) -> borsh::io::Result<()>
where
    W: borsh::io::Write,
{
    let bytes: [u8; 32] = cmx.to_bytes();
    BorshSerialize::serialize(&bytes, writer)
}

#[derive(BorshSerialize, Clone, Copy, Debug, TransparentWrapper)]
#[repr(transparent)]
pub struct ExtractedNoteCommitment(
    #[borsh(serialize_with = "borsh_serialize_extracted_note_commitment")]
    pub  orchard::note::ExtractedNoteCommitment,
);

impl From<orchard::note::ExtractedNoteCommitment> for ExtractedNoteCommitment {
    fn from(cmx: orchard::note::ExtractedNoteCommitment) -> Self {
        Self(cmx)
    }
}

impl<'de> Deserialize<'de> for ExtractedNoteCommitment {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error(
            "Failed to parse extracted note commitment from `{}`",
            const_hex::encode(.0)
        )]
        #[repr(transparent)]
        struct ParseExtractedNoteCommitment([u8; 32]);

        let bytes: [u8; 32] = if deserializer.is_human_readable() {
            const_hex::serde::deserialize(deserializer)?
        } else {
            <[u8; 32] as Deserialize>::deserialize(deserializer)?
        };
        match orchard::note::ExtractedNoteCommitment::from_bytes(&bytes)
            .into_option()
        {
            Some(cmx) => Ok(Self(cmx)),
            None => {
                let err = ParseExtractedNoteCommitment(bytes);
                Err(<D::Error as serde::de::Error>::custom(err))
            }
        }
    }
}

impl Serialize for ExtractedNoteCommitment {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let bytes: [u8; 32] = (&self.0).into();
        if serializer.is_human_readable() {
            const_hex::serde::serialize(bytes, serializer)
        } else {
            <[u8; 32] as Serialize>::serialize(&bytes, serializer)
        }
    }
}

/// Borsh/Serde representation for [`TransmittedNoteCiphertext`].
///
/// Unlike in Zcash, only the compact part of the ciphertext is transmitted.
/// There is no memo, and no authentication tag: whoever decrypts a note checks
/// it against the note commitment, which the proof and the signatures cover.
/// There is no ciphertext for the sender either; wallets remember what they
/// paid.
#[serde_as]
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(bound(deserialize = "
    ByteArrayRepr<{32}>: DeserializeAs<'de, O::Value<[u8; 32]>>,
    ByteArrayRepr<{COMPACT_NOTE_SIZE}>:
        DeserializeAs<'de, O::Value<[u8; COMPACT_NOTE_SIZE]>>,
"))]
struct TransmittedNoteCiphertextRepr<'a, O>
where
    O: Ownership<'a>,
{
    #[serde_as(as = "ByteArrayRepr<{32}>")]
    epk_bytes: O::Value<[u8; 32]>,
    #[serde_as(as = "ByteArrayRepr<{COMPACT_NOTE_SIZE}>")]
    enc_ciphertext: O::Value<[u8; COMPACT_NOTE_SIZE]>,
}

impl From<TransmittedNoteCiphertextRepr<'_, Owned>>
    for orchard::note::TransmittedNoteCiphertext
{
    fn from(repr: TransmittedNoteCiphertextRepr<'_, Owned>) -> Self {
        // Nothing reads the parts that are not transmitted
        let mut enc_ciphertext = [0; ENC_CIPHERTEXT_SIZE];
        enc_ciphertext[..COMPACT_NOTE_SIZE]
            .copy_from_slice(&repr.enc_ciphertext);
        Self {
            epk_bytes: repr.epk_bytes,
            enc_ciphertext: NoteBytesData(enc_ciphertext),
            out_ciphertext: [0; 80],
        }
    }
}

impl<'a> From<&'a orchard::note::TransmittedNoteCiphertext>
    for TransmittedNoteCiphertextRepr<'a, Borrowed<'a>>
{
    fn from(
        encrypted_note: &'a orchard::note::TransmittedNoteCiphertext,
    ) -> Self {
        Self {
            epk_bytes: &encrypted_note.epk_bytes,
            enc_ciphertext: encrypted_note
                .enc_ciphertext
                .0
                .first_chunk()
                .expect("the compact part is a prefix of the ciphertext"),
        }
    }
}

impl<'a, O> BorshSerialize for TransmittedNoteCiphertextRepr<'a, O>
where
    O: Ownership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let Self {
            epk_bytes,
            enc_ciphertext,
        } = self;
        BorshSerialize::serialize(epk_bytes.borrow(), writer)?;
        BorshSerialize::serialize(enc_ciphertext.borrow(), writer)
    }
}

#[derive(Clone, Debug, Deserialize, TransparentWrapper)]
#[repr(transparent)]
#[serde(from = "TransmittedNoteCiphertextRepr<'_, Owned>")]
pub struct TransmittedNoteCiphertext(orchard::note::TransmittedNoteCiphertext);

impl BorshSerialize for TransmittedNoteCiphertext {
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(
            &TransmittedNoteCiphertextRepr::from(self),
            writer,
        )
    }
}

impl From<TransmittedNoteCiphertextRepr<'_, Owned>>
    for TransmittedNoteCiphertext
{
    fn from(repr: TransmittedNoteCiphertextRepr<'_, Owned>) -> Self {
        Self(repr.into())
    }
}

impl<'a> From<&'a TransmittedNoteCiphertext>
    for TransmittedNoteCiphertextRepr<'a, Borrowed<'a>>
{
    fn from(encrypted_note: &'a TransmittedNoteCiphertext) -> Self {
        (&encrypted_note.0).into()
    }
}

impl From<orchard::note::TransmittedNoteCiphertext>
    for TransmittedNoteCiphertext
{
    fn from(encrypted_note: orchard::note::TransmittedNoteCiphertext) -> Self {
        Self(encrypted_note)
    }
}

impl Serialize for TransmittedNoteCiphertext {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(
            &TransmittedNoteCiphertextRepr::from(self),
            serializer,
        )
    }
}

fn borsh_serialize_value_commitment<W>(
    cv_net: &orchard::value::ValueCommitment,
    writer: &mut W,
) -> borsh::io::Result<()>
where
    W: borsh::io::Write,
{
    let bytes: [u8; 32] = cv_net.to_bytes();
    BorshSerialize::serialize(&bytes, writer)
}

/// Borsh/Serde representation for [`ValueCommitment`]
#[derive(Clone, Debug)]
#[repr(transparent)]
struct ValueCommitmentRepr<'a, O>(O::Value<orchard::value::ValueCommitment>)
where
    O: Ownership<'a>;

impl<'a> From<&'a orchard::value::ValueCommitment>
    for ValueCommitmentRepr<'a, Borrowed<'a>>
{
    fn from(value: &'a orchard::value::ValueCommitment) -> Self {
        Self(value)
    }
}

impl<'a, O> BorshSerialize for ValueCommitmentRepr<'a, O>
where
    O: Ownership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        borsh_serialize_value_commitment(self.0.borrow(), writer)
    }
}

impl<'de> Deserialize<'de> for ValueCommitmentRepr<'_, Owned> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error(
            "failed to parse value commitment from `{}`",
            const_hex::encode(.0),
        )]
        #[repr(transparent)]
        struct ParseValueCommitment([u8; 32]);

        let bytes: [u8; 32] = if deserializer.is_human_readable() {
            const_hex::serde::deserialize(deserializer)?
        } else {
            <[u8; 32] as Deserialize>::deserialize(deserializer)?
        };
        match orchard::value::ValueCommitment::from_bytes(&bytes).into_option()
        {
            Some(cv_net) => Ok(Self(cv_net)),
            None => {
                let err = ParseValueCommitment(bytes);
                Err(<D::Error as serde::de::Error>::custom(err))
            }
        }
    }
}

impl<'a, O> Serialize for ValueCommitmentRepr<'a, O>
where
    O: Ownership<'a>,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let bytes: [u8; 32] = self.0.borrow().to_bytes();
        if serializer.is_human_readable() {
            const_hex::serde::serialize(bytes, serializer)
        } else {
            <[u8; 32] as Serialize>::serialize(&bytes, serializer)
        }
    }
}

#[derive(BorshSerialize, Clone, Debug)]
#[repr(transparent)]
pub struct ValueCommitment(
    #[borsh(serialize_with = "borsh_serialize_value_commitment")]
    orchard::value::ValueCommitment,
);

impl From<ValueCommitmentRepr<'_, Owned>> for ValueCommitment {
    fn from(value: ValueCommitmentRepr<'_, Owned>) -> Self {
        Self(value.0)
    }
}

/// Borsh representation for [`CompactAction`]
#[derive(BorshSerialize)]
struct CompactActionRepr {
    nullifier: Nullifier,
    cmx: ExtractedNoteCommitment,
    epk_bytes: [u8; 32],
    enc_ciphertext: [u8; COMPACT_NOTE_SIZE],
}

impl From<&orchard::note_encryption::CompactAction> for CompactActionRepr {
    fn from(action: &orchard::note_encryption::CompactAction) -> Self {
        use zcash_note_encryption::ShieldedOutput;
        // Type is ambiguous without specifying a domain, but the ciphertext
        // does not depend on it
        let enc_ciphertext =
            ShieldedOutput::<IronwoodDomain>::enc_ciphertext_compact(action);
        Self {
            nullifier: action.nullifier().into(),
            cmx: action.cmx().into(),
            epk_bytes: ShieldedOutput::<IronwoodDomain>::ephemeral_key(action)
                .0,
            enc_ciphertext: enc_ciphertext.0,
        }
    }
}

#[repr(transparent)]
struct CompactAction(orchard::note_encryption::CompactAction);

impl BorshSerialize for CompactAction {
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&CompactActionRepr::from(self), writer)
    }
}

impl<A> From<&orchard::Action<A>> for CompactAction {
    fn from(action: &orchard::Action<A>) -> Self {
        Self(action.into())
    }
}

impl From<&CompactAction> for CompactActionRepr {
    fn from(action: &CompactAction) -> Self {
        (&action.0).into()
    }
}

#[derive(Debug, Error)]
#[repr(transparent)]
enum InvalidActionErrorInner {
    #[error("rk is the identity `pallas::Point`")]
    RkIdentityPoint,
}

#[derive(Debug, Error)]
#[error("Invalid orchard action")]
#[repr(transparent)]
pub struct InvalidActionError(#[from] InvalidActionErrorInner);

/// Error constructing an [`orchard::bundle::Bundle`] from deserialized parts.
///
/// As of orchard 0.14, building an authorized bundle can fail if its proof is
/// not the expected size for the number of actions.
#[derive(Debug, Error)]
pub enum InvalidBundleError {
    #[error(transparent)]
    Action(#[from] InvalidActionError),
    #[error("invalid orchard bundle: {0}")]
    Bundle(String),
}

/// Construct an [`orchard::bundle::Bundle`] from its parts, dispatching to the
/// orchard constructor appropriate for the authorization type. This replaces
/// the generic `Bundle::from_parts` that orchard 0.14 removed: authorized
/// bundles go through the fallible, proof-size-checked `try_from_parts`, while
/// effects-only bundles use the infallible `from_parts`.
trait BundleFromParts: BundleAuthorization + Sized {
    fn bundle_from_parts(
        actions: NonEmpty<orchard::Action<Self::SpendAuth>>,
        flags: orchard::bundle::Flags,
        value_balance: i64,
        anchor: orchard::tree::Anchor,
        authorization: Self,
    ) -> Result<orchard::bundle::Bundle<Self, i64>, InvalidBundleError>;
}

impl BundleFromParts for Authorized {
    fn bundle_from_parts(
        actions: NonEmpty<orchard::Action<Self::SpendAuth>>,
        flags: orchard::bundle::Flags,
        value_balance: i64,
        anchor: orchard::tree::Anchor,
        authorization: Self,
    ) -> Result<orchard::bundle::Bundle<Self, i64>, InvalidBundleError> {
        // orchard's `try_from_parts` is defined only for the native
        // `orchard::bundle::Authorized`, so rebuild each action with the native
        // redpallas spend-auth signature type, construct the native bundle, then
        // map the authorization back to the wrapper types used in this crate.
        fn native_action(
            action: orchard::Action<Signature<SpendAuth>>,
        ) -> Result<
            orchard::Action<redpallas::Signature<SpendAuth>>,
            InvalidActionError,
        > {
            orchard::Action::from_parts(
                *action.nullifier(),
                action.rk().clone(),
                *action.cmx(),
                action.encrypted_note().clone(),
                action.cv_net().clone(),
                Signature::peel(action.authorization().clone()),
            )
            .map_err(|_| {
                InvalidActionError(InvalidActionErrorInner::RkIdentityPoint)
            })
        }
        let NonEmpty { head, tail } = actions;
        let head = native_action(head)?;
        let tail = tail
            .into_iter()
            .map(native_action)
            .collect::<Result<Vec<_>, _>>()?;
        let native_actions = NonEmpty { head, tail };
        let native = orchard::bundle::Bundle::<
            orchard::bundle::Authorized,
            i64,
        >::try_from_parts(
            native_actions,
            flags,
            value_balance,
            anchor,
            authorization.0,
            BUNDLE_VERSION,
        )
        .map_err(|err| InvalidBundleError::Bundle(err.to_string()))?;
        let bundle = native.map_authorization(
            &mut (),
            |_: &mut (),
             _: &orchard::bundle::Authorized,
             spend_auth: redpallas::Signature<SpendAuth>| {
                Signature::<SpendAuth>::wrap(spend_auth)
            },
            |_: &mut (), auth: orchard::bundle::Authorized| Authorized(auth),
        );
        Ok(bundle)
    }
}

/// Borsh/Serde representation for [`Action`]
#[serde_as]
#[derive(Deserialize, Educe, Serialize)]
#[educe(Debug(bound(
    VerificationKeyRepr<'a, SpendAuth, O>: std::fmt::Debug,
    O::Value<TransmittedNoteCiphertext>: std::fmt::Debug,
    ValueCommitmentRepr<'a, O>: std::fmt::Debug,
    O::Value<Auth>: std::fmt::Debug,
)))]
#[serde(bound(
    deserialize = "
        VerificationKeyRepr<'a, SpendAuth, O>: Deserialize<'de>,
        O::Value<TransmittedNoteCiphertext>: Deserialize<'de>,
        ValueCommitmentRepr<'a, O>: Deserialize<'de>,
        O::Value<Auth>: Deserialize<'de>,
    ",
    serialize = "Auth: Serialize"
))]
struct ActionRepr<'a, Auth, O>
where
    Auth: 'a,
    O: Ownership<'a>,
{
    nullifier: Nullifier,
    rk: VerificationKeyRepr<'a, SpendAuth, O>,
    cmx: ExtractedNoteCommitment,
    #[serde_as(as = "SerializeBorrow<TransmittedNoteCiphertext>")]
    encrypted_note: O::Value<TransmittedNoteCiphertext>,
    cv_net: ValueCommitmentRepr<'a, O>,
    #[serde_as(as = "SerializeBorrow<Auth>")]
    authorization: O::Value<Auth>,
}

impl<'a, Auth, O> BorshSerialize for ActionRepr<'a, Auth, O>
where
    Auth: BorshSerialize,
    O: Ownership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let Self {
            nullifier,
            rk,
            cmx,
            encrypted_note,
            cv_net,
            authorization,
        } = self;
        BorshSerialize::serialize(nullifier, writer)?;
        BorshSerialize::serialize(rk, writer)?;
        BorshSerialize::serialize(cmx, writer)?;
        BorshSerialize::serialize(encrypted_note.borrow(), writer)?;
        BorshSerialize::serialize(cv_net, writer)?;
        BorshSerialize::serialize(authorization.borrow(), writer)
    }
}

impl<'a, Auth> From<&'a orchard::Action<Auth>>
    for ActionRepr<'a, Auth, Borrowed<'a>>
{
    fn from(action: &'a orchard::Action<Auth>) -> Self {
        Self {
            nullifier: (*action.nullifier()).into(),
            rk: action.rk().into(),
            cmx: (*action.cmx()).into(),
            encrypted_note: TransmittedNoteCiphertext::wrap_ref(
                action.encrypted_note(),
            ),
            cv_net: action.cv_net().into(),
            authorization: action.authorization(),
        }
    }
}

impl<Auth> TryFrom<ActionRepr<'_, Auth, Owned>> for orchard::Action<Auth> {
    type Error = InvalidActionError;

    fn try_from(
        repr: ActionRepr<'_, Auth, Owned>,
    ) -> Result<Self, Self::Error> {
        Self::from_parts(
            repr.nullifier.0,
            repr.rk.0,
            repr.cmx.0,
            repr.encrypted_note.0,
            ValueCommitment::from(repr.cv_net).0,
            repr.authorization,
        )
        .map_err(|_| {
            InvalidActionError(InvalidActionErrorInner::RkIdentityPoint)
        })
    }
}

#[derive(Clone, Debug, Deserialize, TransparentWrapper)]
#[repr(transparent)]
#[serde(
    bound = "Auth: 'de, ActionRepr<'de, Auth, Owned>: Deserialize<'de>",
    try_from = "ActionRepr<Auth, Owned>"
)]
pub struct Action<Auth>(orchard::Action<Auth>);

impl<Auth> Action<Auth> {
    pub fn new(
        nf: Nullifier,
        rk: VerificationKey<SpendAuth>,
        cmx: ExtractedNoteCommitment,
        encrypted_note: TransmittedNoteCiphertext,
        cv_net: ValueCommitment,
        authorization: Auth,
    ) -> Result<Self, InvalidActionError> {
        orchard::Action::from_parts(
            nf.0,
            rk.0,
            cmx.0,
            encrypted_note.0,
            cv_net.0,
            authorization,
        )
        .map(Self)
        .map_err(|_| {
            InvalidActionError(InvalidActionErrorInner::RkIdentityPoint)
        })
    }

    pub fn cmx(&self) -> &ExtractedNoteCommitment {
        ExtractedNoteCommitment::wrap_ref(self.0.cmx())
    }

    pub fn nullifier(&self) -> &Nullifier {
        Nullifier::wrap_ref(self.0.nullifier())
    }

    pub fn encrypted_note(&self) -> &TransmittedNoteCiphertext {
        TransmittedNoteCiphertext::wrap_ref(self.0.encrypted_note())
    }

    pub fn authorization(&self) -> &Auth {
        self.0.authorization()
    }
}

impl<Auth> TryFrom<ActionRepr<'_, Auth, Owned>> for Action<Auth> {
    type Error = InvalidActionError;

    fn try_from(
        repr: ActionRepr<'_, Auth, Owned>,
    ) -> Result<Self, Self::Error> {
        repr.try_into().map(Self)
    }
}

impl<'a, Auth> From<&'a Action<Auth>> for ActionRepr<'a, Auth, Borrowed<'a>> {
    fn from(action: &'a Action<Auth>) -> Self {
        (&action.0).into()
    }
}

impl<'a, Auth> From<&'a Action<Auth>> for CompactAction {
    fn from(action: &'a Action<Auth>) -> Self {
        (&action.0).into()
    }
}

impl<Auth> BorshSerialize for Action<Auth>
where
    Auth: BorshSerialize,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&ActionRepr::from(self), writer)
    }
}

impl<Auth> Serialize for Action<Auth>
where
    Auth: Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(&ActionRepr::from(self), serializer)
    }
}

impl<Auth> utoipa::PartialSchema for Action<Auth> {
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        let obj = utoipa::openapi::Object::new();
        utoipa::openapi::RefOr::T(utoipa::openapi::Schema::Object(obj))
    }
}

impl<Auth> ToSchema for Action<Auth> {
    fn name() -> Cow<'static, str> {
        Cow::Borrowed("OrchardAction")
    }
}

#[derive(Clone, Copy, Debug, TransparentWrapper)]
#[repr(transparent)]
pub struct BundleFlags(orchard::bundle::Flags);

impl BundleFlags {
    /// The flag set with both spends and outputs enabled.
    pub const ENABLED: Self = Self(orchard::bundle::Flags::ENABLED);

    /// The flag set with spends disabled.
    pub const SPENDS_DISABLED: Self =
        Self(orchard::bundle::Flags::SPENDS_DISABLED);

    pub fn spends_enabled(&self) -> bool {
        self.0.spends_enabled()
    }

    fn to_byte(self) -> u8 {
        self.0
            .to_byte(BUNDLE_VERSION)
            .expect("every flag set is representable in the bundle version")
    }
}

impl BorshSerialize for BundleFlags {
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&self.to_byte(), writer)
    }
}

impl<'de> Deserialize<'de> for BundleFlags {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error("unexpected bits set in bundle flags ({0:x})")]
        #[repr(transparent)]
        struct UnexpectedBits(u8);

        let repr: u8 = u8::deserialize(deserializer)?;
        match orchard::bundle::Flags::from_byte(repr, BUNDLE_VERSION) {
            Some(flags) => Ok(Self(flags)),
            None => {
                let err = UnexpectedBits(repr);
                Err(<D::Error as serde::de::Error>::custom(err))
            }
        }
    }
}

impl Serialize for BundleFlags {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(&self.to_byte(), serializer)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, TransparentWrapper)]
#[repr(transparent)]
pub struct Anchor(orchard::tree::Anchor);

impl Anchor {
    pub fn empty_tree() -> Self {
        Self(orchard::tree::Anchor::empty_tree())
    }
}

impl std::fmt::Display for Anchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        const_hex::encode(self.0.to_bytes()).fmt(f)
    }
}

impl BorshSerialize for Anchor {
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&self.0.to_bytes(), writer)
    }
}

impl<'de> Deserialize<'de> for Anchor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error("invalid anchor (`{}`)", const_hex::encode(.0))]
        #[repr(transparent)]
        struct InvalidAnchor([u8; 32]);

        let bytes: [u8; 32] = if deserializer.is_human_readable() {
            const_hex::serde::deserialize(deserializer)?
        } else {
            <[u8; 32] as Deserialize>::deserialize(deserializer)?
        };
        match orchard::tree::Anchor::from_bytes(bytes).into_option() {
            Some(anchor) => Ok(Self(anchor)),
            None => {
                let err = InvalidAnchor(bytes);
                Err(<D::Error as serde::de::Error>::custom(err))
            }
        }
    }
}

impl From<MerkleHashOrchard> for Anchor {
    fn from(anchor: MerkleHashOrchard) -> Self {
        Self(anchor.into())
    }
}

impl Serialize for Anchor {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if serializer.is_human_readable() {
            const_hex::serde::serialize(self.0.to_bytes(), serializer)
        } else {
            Serialize::serialize(&self.0.to_bytes(), serializer)
        }
    }
}

/// Borsh/Serde representation for [`BundleProof`]
#[serde_as]
#[derive(Deserialize, Serialize)]
#[repr(transparent)]
#[serde(bound(deserialize = "BytesRepr: DeserializeAs<'de, O::Value<u8>>"))]
struct BundleProofRepr<'a, O>(#[serde_as(as = "BytesRepr")] O::Value<u8>)
where
    O: SliceOwnership<'a>;

impl<'a, O> BorshSerialize for BundleProofRepr<'a, O>
where
    O: SliceOwnership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(self.0.borrow(), writer)
    }
}

impl<'a> From<&'a orchard::Proof> for BundleProofRepr<'a, Borrowed<'a>> {
    fn from(proof: &'a orchard::Proof) -> Self {
        Self(proof.as_ref())
    }
}

impl From<BundleProofRepr<'_, OwnedVec>> for orchard::Proof {
    fn from(repr: BundleProofRepr<'_, OwnedVec>) -> Self {
        Self::new(repr.0)
    }
}

#[derive(Debug, Deserialize, TransparentWrapper)]
#[repr(transparent)]
#[serde(from = "BundleProofRepr<'_, OwnedVec>")]
pub struct BundleProof(orchard::Proof);

impl BorshSerialize for BundleProof {
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&BundleProofRepr::from(self), writer)
    }
}

impl From<BundleProofRepr<'_, OwnedVec>> for BundleProof {
    fn from(repr: BundleProofRepr<'_, OwnedVec>) -> Self {
        Self(repr.into())
    }
}

impl<'a> From<&'a BundleProof> for BundleProofRepr<'a, Borrowed<'a>> {
    fn from(proof: &'a BundleProof) -> Self {
        (&proof.0).into()
    }
}

impl Serialize for BundleProof {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(&BundleProofRepr::from(self), serializer)
    }
}

/// Borsh/Serde representation for [`Authorized`]
#[serde_as]
#[derive(Deserialize, Serialize)]
#[serde(bound(deserialize = "
    O::Value<BundleProof>: Deserialize<'de>,
    O::Value<Signature<Binding>>: Deserialize<'de>,
"))]
struct AuthorizedRepr<'a, O>
where
    O: Ownership<'a>,
{
    #[serde_as(as = "SerializeBorrow<BundleProof>")]
    proof: O::Value<BundleProof>,
    #[serde_as(as = "SerializeBorrow<Signature<Binding>>")]
    binding_signature: O::Value<Signature<Binding>>,
}

impl<'a, O> BorshSerialize for AuthorizedRepr<'a, O>
where
    O: Ownership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let Self {
            proof,
            binding_signature,
        } = self;
        BorshSerialize::serialize(proof.borrow(), writer)?;
        BorshSerialize::serialize(binding_signature.borrow(), writer)
    }
}

impl<'a> From<&'a orchard::bundle::Authorized>
    for AuthorizedRepr<'a, Borrowed<'a>>
{
    fn from(auth: &'a orchard::bundle::Authorized) -> Self {
        Self {
            proof: BundleProof::wrap_ref(auth.proof()),
            binding_signature: Signature::wrap_ref(auth.binding_signature()),
        }
    }
}

impl From<AuthorizedRepr<'_, Owned>> for orchard::bundle::Authorized {
    fn from(repr: AuthorizedRepr<'_, Owned>) -> Self {
        Self::from_parts(repr.proof.0, repr.binding_signature.0)
    }
}

#[derive(Clone, Debug, Deserialize, TransparentWrapper)]
#[repr(transparent)]
#[serde(from = "AuthorizedRepr<'_, Owned>")]
pub struct Authorized(orchard::bundle::Authorized);

impl Authorized {
    pub fn proof(&self) -> &BundleProof {
        BundleProof::wrap_ref(self.0.proof())
    }

    pub fn binding_signature(&self) -> &Signature<Binding> {
        Signature::wrap_ref(self.0.binding_signature())
    }
}

impl orchard::bundle::Authorization for Authorized {
    type Anchor = orchard::Anchor;
    type SpendAuth = Signature<SpendAuth>;
}

impl BorshSerialize for Authorized {
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&AuthorizedRepr::from(self), writer)
    }
}

impl<'a> From<&'a Authorized> for AuthorizedRepr<'a, Borrowed<'a>> {
    fn from(auth: &'a Authorized) -> Self {
        (&auth.0).into()
    }
}

impl From<AuthorizedRepr<'_, Owned>> for Authorized {
    fn from(repr: AuthorizedRepr<'_, Owned>) -> Self {
        Self(repr.into())
    }
}

impl Serialize for Authorized {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(&AuthorizedRepr::from(self), serializer)
    }
}

/// Serde representation for [`Rho`]
#[serde_as]
#[derive(Debug, Deserialize, Serialize)]
#[repr(transparent)]
#[serde(transparent)]
struct RhoRepr(#[serde_as(as = "ByteArrayRepr<{32}>")] [u8; 32]);

#[derive(Clone, Copy, Debug, TransparentWrapper)]
#[repr(transparent)]
struct Rho(orchard::note::Rho);

impl<'de> Deserialize<'de> for Rho {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error("invalid rho (`{}`)", const_hex::encode(.0))]
        #[repr(transparent)]
        struct InvalidRho([u8; 32]);

        let repr = RhoRepr::deserialize(deserializer)?;
        match orchard::note::Rho::from_bytes(&repr.0).into_option() {
            Some(rho) => Ok(Self(rho)),
            None => {
                let err = InvalidRho(repr.0);
                Err(<D::Error as serde::de::Error>::custom(err))
            }
        }
    }
}

impl Serialize for Rho {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr = RhoRepr(self.0.to_bytes());
        Serialize::serialize(&repr, serializer)
    }
}

#[derive(Debug, Error)]
#[error(
    "Invalid rseed (`{}`) for rho (`{}`)",
    const_hex::encode(.rho.0.to_bytes()),
    const_hex::encode(.rseed),
)]
struct RandomSeedError {
    rho: Rho,
    rseed: [u8; 32],
}

/// Serde representation for [`RandomSeed`]
#[serde_as]
#[derive(Debug, Deserialize, Serialize)]
#[repr(transparent)]
#[serde(transparent)]
struct RandomSeedRepr(#[serde_as(as = "ByteArrayRepr<{32}>")] [u8; 32]);

#[derive(Clone, Copy, Debug)]
#[repr(transparent)]
struct RandomSeed(orchard::note::RandomSeed);

impl TryFrom<(&Rho, RandomSeedRepr)> for RandomSeed {
    type Error = RandomSeedError;

    fn try_from(
        (rho, repr): (&Rho, RandomSeedRepr),
    ) -> Result<Self, Self::Error> {
        match orchard::note::RandomSeed::from_bytes(repr.0, &rho.0)
            .into_option()
        {
            Some(rseed) => Ok(Self(rseed)),
            None => Err(Self::Error {
                rho: *rho,
                rseed: repr.0,
            }),
        }
    }
}

impl Serialize for RandomSeed {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr = RandomSeedRepr(*self.0.as_bytes());
        Serialize::serialize(&repr, serializer)
    }
}

/// Serde representation for [`Note`]
#[derive(Debug, Deserialize, Serialize)]
struct NoteRepr {
    recipient: Address,
    value: u64,
    rho: Rho,
    rseed: RandomSeedRepr,
}

#[derive(Clone, Copy, Debug, TransparentWrapper)]
#[repr(transparent)]
pub struct Note(orchard::Note);

impl Note {
    pub fn recipient(&self) -> Address {
        Address(self.0.recipient())
    }

    pub fn value(&self) -> Amount {
        Amount::from_grains(self.0.value().inner())
    }

    pub fn nullifier(&self, fvk: &FullViewingKey) -> Nullifier {
        Nullifier::wrap(self.0.nullifier(fvk))
    }

    /// The commitment that is appended to the note commitment tree
    pub fn cmx(&self) -> ExtractedNoteCommitment {
        let cmx: orchard::note::ExtractedNoteCommitment =
            self.0.commitment().into();
        cmx.into()
    }
}

impl<'de> Deserialize<'de> for Note {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Debug, Error)]
        #[error("invalid note")]
        struct InvalidNote;

        let NoteRepr {
            recipient,
            value,
            rho,
            rseed,
        } = NoteRepr::deserialize(deserializer)?;
        let rseed = RandomSeed::try_from((&rho, rseed)).map_err(|err| {
            let err_msg = format!("{:+}", errors::fmt(&err));
            <D::Error as serde::de::Error>::custom(err_msg)
        })?;
        let note = orchard::Note::from_parts(
            recipient.0,
            orchard::value::NoteValue::from_raw(value),
            rho.0,
            rseed.0,
            BUNDLE_VERSION.note_version(),
        )
        .into_option();
        match note {
            Some(rseed) => Ok(Self(rseed)),
            None => Err(<D::Error as serde::de::Error>::custom(InvalidNote)),
        }
    }
}

impl Serialize for Note {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr = NoteRepr {
            recipient: Address::wrap(self.0.recipient()),
            value: self.0.value().inner(),
            rho: Rho::wrap(self.0.rho()),
            rseed: RandomSeedRepr(*self.0.rseed().as_bytes()),
        };
        Serialize::serialize(&repr, serializer)
    }
}

/// The proving key for the Orchard Action circuit
pub static PROVING_KEY: LazyLock<ProvingKey> =
    LazyLock::new(|| ProvingKey::build(BUNDLE_VERSION.circuit_version()));

/// The verifying key for the Orchard Action circuit
pub static VERIFYING_KEY: LazyLock<VerifyingKey> =
    LazyLock::new(|| VerifyingKey::build(BUNDLE_VERSION.circuit_version()));

/// Errors when trying to verify a bundle proof
#[derive(Debug, Error)]
#[error("Error verifying bundle proof")]
#[repr(transparent)]
pub struct BundleProofVerificationError(#[from] halo2_proofs::plonk::Error);

/// Safely peel the wrapper type of an [`NonEmpty<Wrapper>`]
fn peel_nonempty<T, U>(nonempty: NonEmpty<U>) -> NonEmpty<T>
where
    U: TransparentWrapper<T>,
{
    let NonEmpty { head, tail } = nonempty;
    let head = U::peel(head);
    let tail = U::peel_vec(tail);
    NonEmpty { head, tail }
}

/// Safely wrap the inner type of an [`&NonEmpty<Inner>`]
fn wrap_nonempty_ref<T, U>(nonempty: &'_ NonEmpty<T>) -> &'_ NonEmpty<U>
where
    U: TransparentWrapper<T>,
{
    // SAFETY: guaranteed to be safe by TransparentWrapper
    unsafe { std::mem::transmute(nonempty) }
}

/// Safely wrap the proof type of an [`InProgress<orchard::Proof, S>`]
fn wrap_inprogress_proof<S>(
    in_progress: InProgress<orchard::Proof, S>,
) -> InProgress<BundleProof, S>
where
    S: InProgressSignatures,
{
    // SAFETY: guaranteed to be safe by TransparentWrapper
    let res = unsafe { std::mem::transmute_copy(&in_progress) };
    std::mem::forget(in_progress);
    res
}

/// Safely peel the proof type of an [`InProgress<orchard::Proof, S>`]
fn peel_inprogress_proof<S>(
    in_progress: InProgress<BundleProof, S>,
) -> InProgress<orchard::Proof, S>
where
    S: InProgressSignatures,
{
    // SAFETY: guaranteed to be safe by TransparentWrapper
    let res = unsafe { std::mem::transmute_copy(&in_progress) };
    std::mem::forget(in_progress);
    res
}

/// Borsh/Serde representation for [`Bundle`]
#[serde_as]
#[derive(Deserialize, Educe, Serialize)]
#[educe(Debug(bound(
    O::Value<NonEmpty<Action<Auth::SpendAuth>>>: std::fmt::Debug,
    O::Value<Auth>: std::fmt::Debug,
)))]
#[serde(bound(
    serialize = "Auth: Serialize, Auth::SpendAuth: Serialize",
    deserialize = "
        O::Value<Auth>: Deserialize<'de>,
        O::Value<NonEmpty<Action<Auth::SpendAuth>>>: Deserialize<'de>
    ",
))]
struct BundleRepr<'a, Auth, O>
where
    Auth: BundleAuthorization + 'a,
    O: Ownership<'a>,
{
    #[serde_as(as = "SerializeBorrow<NonEmpty<Action<Auth::SpendAuth>>>")]
    actions: O::Value<NonEmpty<Action<Auth::SpendAuth>>>,
    flags: BundleFlags,
    balance: i64,
    anchor: Anchor,
    #[serde_as(as = "SerializeBorrow<Auth>")]
    authorization: O::Value<Auth>,
}

impl<'a, Auth, O> BundleRepr<'a, Auth, O>
where
    Auth: BundleAuthorization + 'a,
    O: Ownership<'a>,
{
    /// Borsh serialize without including authorizations, nor the anchor. The
    /// order is that of ZIP-244, without the parts of ciphertexts that are not
    /// transmitted. As in Zcash's v6 transactions (ZIP 374), the anchor is not
    /// signed, so that spends can be signed before their notes are mined: the
    /// proof binds the spent notes to the anchor, and the nullifiers bind the
    /// signatures to the notes.
    fn borsh_serialize_without_auth<W>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()>
    where
        W: std::io::Write,
    {
        let Self {
            actions,
            flags,
            balance,
            anchor: _,
            authorization: _,
        } = self;
        // Compact actions
        for action in actions.borrow() {
            BorshSerialize::serialize(&CompactAction::from(action), writer)?;
        }
        // Non-compact action items
        for action in actions.borrow() {
            let ActionRepr {
                nullifier: _,
                rk,
                cmx: _,
                encrypted_note: _,
                cv_net,
                authorization: _,
            } = action.into();
            BorshSerialize::serialize(&cv_net, writer)?;
            BorshSerialize::serialize(&rk, writer)?;
        }
        // Bundle flags
        BorshSerialize::serialize(&flags, writer)?;
        // Value balance
        BorshSerialize::serialize(balance, writer)?;
        Ok(())
    }
}

/// Serialization structure as defined in ZIP-244.
impl<'a, O> BorshSerialize for BundleRepr<'a, Authorized, O>
where
    O: Ownership<'a>,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        let () = self.borsh_serialize_without_auth(writer)?;
        // Anchor
        BorshSerialize::serialize(&self.anchor, writer)?;
        // Proof
        BorshSerialize::serialize(self.authorization.borrow().proof(), writer)?;
        // Spend Auths
        for action in self.actions.borrow() {
            BorshSerialize::serialize(action.authorization(), writer)?;
        }
        // Binding signature
        let binding_sig = self.authorization.borrow().binding_signature();
        BorshSerialize::serialize(binding_sig, writer)?;
        Ok(())
    }
}

impl<Auth> TryFrom<BundleRepr<'_, Auth, Owned>>
    for orchard::bundle::Bundle<Auth, i64>
where
    Auth: BundleFromParts,
{
    type Error = InvalidBundleError;

    fn try_from(
        repr: BundleRepr<'_, Auth, Owned>,
    ) -> Result<Self, Self::Error> {
        Auth::bundle_from_parts(
            peel_nonempty(repr.actions),
            repr.flags.0,
            repr.balance,
            repr.anchor.0,
            repr.authorization,
        )
    }
}

#[derive(Debug, Deserialize, Educe)]
#[educe(Clone(bound(Auth: Clone, Auth::SpendAuth: Clone)))]
#[repr(transparent)]
#[serde(
    bound = "Auth: BundleFromParts + 'de, BundleRepr<'de, Auth, Owned>: Deserialize<'de>",
    try_from = "BundleRepr<Auth, Owned>"
)]
pub struct Bundle<Auth>(orchard::bundle::Bundle<Auth, i64>)
where
    Auth: BundleAuthorization;

impl<Auth> Bundle<Auth>
where
    Auth: BundleAuthorization,
{
    fn peel_ref<Inner>(&self) -> &Bundle<Inner>
    where
        Auth: TransparentWrapper<Inner>,
        Auth::SpendAuth: TransparentWrapper<Inner::SpendAuth>,
        Inner: BundleAuthorization,
    {
        // SAFETY: guaranteed to be safe by TransparentWrapper impls
        unsafe { std::mem::transmute(self) }
    }

    fn wrap<Wrapper>(self) -> Bundle<Wrapper>
    where
        Wrapper: TransparentWrapper<Auth>,
        Wrapper::SpendAuth: TransparentWrapper<Auth::SpendAuth>,
        Wrapper: BundleAuthorization,
    {
        Bundle(self.0.map_authorization(
            &mut (),
            |_: &mut (), _: &Auth, spend_auth: Auth::SpendAuth| {
                Wrapper::SpendAuth::wrap(spend_auth)
            },
            |_: &mut (), auth: Auth| Wrapper::wrap(auth),
        ))
    }

    pub fn actions(&self) -> &NonEmpty<Action<Auth::SpendAuth>> {
        wrap_nonempty_ref(self.0.actions())
    }

    pub fn flags(&self) -> &BundleFlags {
        BundleFlags::wrap_ref(self.0.flags())
    }

    /// Net value (grains) that leaves the shielded pool
    pub fn value_balance(&self) -> i64 {
        *self.0.value_balance()
    }

    pub fn anchor(&self) -> &Anchor {
        Anchor::wrap_ref(self.0.anchor())
    }

    pub fn authorization(&self) -> &Auth {
        self.0.authorization()
    }

    /// Find the outputs that belong to any of the keys.
    /// Returns their notes, and the indexes of their actions.
    pub fn decrypt_outputs_with_keys(
        &self,
        keys: &[IncomingViewingKey],
    ) -> Vec<(usize, Note)> {
        let keys: Vec<_> =
            keys.iter().map(PreparedIncomingViewingKey::new).collect();
        self.0
            .actions()
            .iter()
            .enumerate()
            .filter_map(|(idx, action)| {
                let domain = IronwoodDomain::for_action(action);
                let (note, _address) = keys.iter().find_map(|key| {
                    try_compact_note_decryption(&domain, key, action)
                })?;
                Some((idx, Note::wrap(note)))
            })
            .collect()
    }

    pub fn binding_validating_key(&self) -> VerificationKey<Binding> {
        VerificationKey(self.0.binding_validating_key())
    }

    /// These must be appended to the incremental note commitment merkle tree
    /// when a block is connected.
    pub fn extracted_note_commitments(
        &self,
    ) -> impl DoubleEndedIterator<Item = &ExtractedNoteCommitment> {
        self.actions().iter().map(Action::cmx)
    }

    /// Must be added to the nullifier set when a block is connected.
    pub fn nullifiers(&self) -> impl DoubleEndedIterator<Item = &Nullifier> {
        self.actions().iter().map(Action::nullifier)
    }

    /// Borsh serialize without including authorizations as defined in ZIP-244,
    /// nor the anchor, as in ZIP 374.
    pub fn borsh_serialize_without_auth<W>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()>
    where
        W: std::io::Write,
    {
        BundleRepr::from(self).borsh_serialize_without_auth(writer)
    }
}

impl<S> Bundle<InProgress<Unproven, S>>
where
    S: InProgressSignatures,
{
    pub fn create_proof<R>(
        self,
        rng: R,
    ) -> Result<Bundle<InProgress<BundleProof, S>>, BuildError>
    where
        R: CryptoRng,
    {
        let bundle = self.0.create_proof(&PROVING_KEY, rng)?.map_authorization(
            &mut (),
            |_: &mut (),
             _: &InProgress<orchard::Proof, S>,
             spend_auth: <S as InProgressSignatures>::SpendAuth| {
                spend_auth
            },
            |&mut (), auth: InProgress<orchard::Proof, S>| {
                wrap_inprogress_proof(auth)
            },
        );
        Ok(Bundle(bundle))
    }
}

impl Bundle<InProgress<BundleProof, Unauthorized>> {
    pub fn apply_signatures<R>(
        self,
        rng: R,
        sighash: [u8; 32],
        signing_keys: &[SpendAuthorizingKey],
    ) -> Result<Bundle<Authorized>, BuildError>
    where
        R: CryptoRng,
    {
        let bundle = self.0.map_authorization(
            &mut (),
            |_: &mut (), _: &InProgress<BundleProof, Unauthorized>,
                spend_auth: <Unauthorized as InProgressSignatures>::SpendAuth
            | spend_auth,
            |&mut (), auth: InProgress<BundleProof, Unauthorized>|
                peel_inprogress_proof(auth),
        );
        bundle
            .apply_signatures(rng, sighash, signing_keys)
            .map(|bundle| Bundle(bundle).wrap())
    }
}

impl Bundle<Authorized> {
    pub fn verify_proof(&self) -> Result<(), BundleProofVerificationError> {
        self.peel_ref()
            .0
            .verify_proof(&VERIFYING_KEY)
            .map_err(BundleProofVerificationError)
    }

    /// Verify the spend authorization signature on every action against the
    /// provided sighash.
    pub fn verify_spend_auth_signatures(
        &self,
        sighash: &[u8],
    ) -> Result<(), SignatureVerificationError> {
        for action in self.0.actions().iter() {
            let () = action
                .rk()
                .verify(sighash, Signature::peel_ref(action.authorization()))
                .map_err(SignatureVerificationError)?;
        }
        Ok(())
    }
}

impl<Auth> BorshSerialize for Bundle<Auth>
where
    Auth: BundleAuthorization,
    for<'a> BundleRepr<'a, Auth, Borrowed<'a>>: BorshSerialize,
{
    fn serialize<W: std::io::Write>(
        &self,
        writer: &mut W,
    ) -> std::io::Result<()> {
        BorshSerialize::serialize(&BundleRepr::from(self), writer)
    }
}

impl<Auth> TryFrom<BundleRepr<'_, Auth, Owned>> for Bundle<Auth>
where
    Auth: BundleFromParts,
{
    type Error = InvalidBundleError;

    fn try_from(
        repr: BundleRepr<'_, Auth, Owned>,
    ) -> Result<Self, Self::Error> {
        Ok(Self(repr.try_into()?))
    }
}

impl<'a, Auth> From<&'a Bundle<Auth>> for BundleRepr<'a, Auth, Borrowed<'a>>
where
    Auth: BundleAuthorization,
{
    fn from(bundle: &'a Bundle<Auth>) -> Self {
        Self {
            actions: bundle.actions(),
            flags: *bundle.flags(),
            balance: bundle.value_balance(),
            anchor: *bundle.anchor(),
            authorization: bundle.authorization(),
        }
    }
}

impl<Auth> Serialize for Bundle<Auth>
where
    Auth: BundleAuthorization + Serialize,
    Auth::SpendAuth: Serialize,
{
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        Serialize::serialize(&BundleRepr::from(self), serializer)
    }
}

impl<Auth> utoipa::PartialSchema for Bundle<Auth>
where
    Auth: BundleAuthorization,
{
    fn schema() -> utoipa::openapi::RefOr<utoipa::openapi::schema::Schema> {
        let obj = utoipa::openapi::Object::new();
        utoipa::openapi::RefOr::T(utoipa::openapi::Schema::Object(obj))
    }
}

impl<Auth> utoipa::ToSchema for Bundle<Auth>
where
    Auth: BundleAuthorization,
{
    fn name() -> Cow<'static, str> {
        Cow::Borrowed("OrchardBundle")
    }
}

pub type UnauthorizedBundle = Bundle<InProgress<Unproven, Unauthorized>>;

/// Wrapper for borsh encoding without auth
#[derive(Educe, TransparentWrapper)]
#[educe(Clone, Debug)]
#[repr(transparent)]
pub struct BorshSerializeWithoutAuth<Auth: BundleAuthorization>(
    pub Bundle<Auth>,
);

impl<Auth> BorshSerializeWithoutAuth<Auth>
where
    Auth: BundleAuthorization,
{
    #[inline(always)]
    pub fn wrap_ref(bundle: &Bundle<Auth>) -> &Self {
        <Self as TransparentWrapper<_>>::wrap_ref(bundle)
    }
}

impl<Auth> BorshSerialize for BorshSerializeWithoutAuth<Auth>
where
    Auth: BundleAuthorization,
{
    #[inline(always)]
    fn serialize<W>(&self, writer: &mut W) -> std::io::Result<()>
    where
        W: std::io::Write,
    {
        self.0.borsh_serialize_without_auth(writer)
    }
}

/// Builder for [`Bundle`]
#[derive(Debug, TransparentWrapper)]
#[repr(transparent)]
pub struct Builder(orchard::builder::Builder);

impl Builder {
    /// If `bundle_required` is set to true, a bundle will be produced even if
    /// no spends or outputs have been added to the bundle;
    /// in such a circumstance, all of the actions in the resulting bundle will
    /// be dummies.
    pub fn new(
        flags: BundleFlags,
        bundle_required: bool,
        anchor: Anchor,
    ) -> Result<Self, BuildError> {
        let bundle_type = BundleType::Transactional {
            bundle_required,
            pad_to_minimum: None,
        };
        orchard::builder::Builder::new(
            bundle_type,
            BUNDLE_VERSION,
            flags.0,
            anchor.0,
        )
        .map(Self)
    }

    /// Builder whose anchor, and the Merkle paths of its spends, are set only
    /// after its spends are signed ([ZIP 374]). Spends are added with
    /// [`Self::add_spend_unwitnessed`], and the bundle is built with
    /// [`Self::build_external`]. This lets a note be spent by transactions
    /// that are signed before the note is mined.
    ///
    /// [ZIP 374]: https://zips.z.cash/zip-0374
    pub fn new_anchor_deferred(
        flags: BundleFlags,
        bundle_required: bool,
    ) -> Result<Self, BuildError> {
        let bundle_type = BundleType::Transactional {
            bundle_required,
            pad_to_minimum: None,
        };
        // Our txid does not hash the anchor, like the txid of a v6
        // transaction
        orchard::builder::Builder::new_with_anchor_deferred(
            bundle_type,
            BUNDLE_VERSION,
            flags.0,
            orchard::bundle::TxVersion::V6,
        )
        .map(Self)
    }

    /// Builder for a coinbase bundle, which cannot spend anything
    pub fn new_coinbase() -> Result<Self, BuildError> {
        orchard::builder::Builder::new(
            BundleType::Coinbase,
            BUNDLE_VERSION,
            BundleFlags::SPENDS_DISABLED.0,
            Anchor::empty_tree().0,
        )
        .map(Self)
    }

    pub fn add_spend(
        &mut self,
        fvk: FullViewingKey,
        note: Note,
        merkle_path: MerklePath,
    ) -> Result<(), SpendError> {
        self.0.add_spend(fvk, note.0, merkle_path)
    }

    /// Spend a note without its Merkle path, in a builder from
    /// [`Self::new_anchor_deferred`]. The note need not be mined yet.
    pub fn add_spend_unwitnessed(
        &mut self,
        fvk: FullViewingKey,
        note: Note,
    ) -> Result<(), SpendError> {
        self.0.add_spend_unwitnessed(fvk, note.0)
    }

    pub fn add_output(
        &mut self,
        recipient: Address,
        value: NoteValue,
    ) -> Result<(), OutputError> {
        // Neither the memo nor the ciphertext for the sender are transmitted
        self.0.add_output(None, recipient.0, value, [0; 512])
    }

    pub fn spends(&self) -> &Vec<impl orchard::builder::InputView<()>> {
        self.0.spends()
    }

    pub fn outputs(&self) -> &Vec<impl orchard::builder::OutputView> {
        self.0.outputs()
    }

    /// Net value (grains) that leaves the shielded pool
    pub fn value_balance(&self) -> Result<i64, BalanceError> {
        self.0.value_balance()
    }

    pub fn build<R>(
        self,
        rng: R,
    ) -> Result<Option<(UnauthorizedBundle, BundleMetadata)>, BuildError>
    where
        R: CryptoRng,
    {
        let res = self
            .0
            .build(rng)?
            .map(|(bundle, meta)| (Bundle(bundle), meta));
        Ok(res)
    }

    /// Build a bundle whose spends are signed elsewhere, such as by FROST
    /// signers, who need each spend's randomizer
    pub fn build_external<R>(
        self,
        rng: R,
    ) -> Result<(ExternallySigned, BundleMetadata), BuildError>
    where
        R: CryptoRng,
    {
        let (bundle, meta) = self.0.build_for_pczt(rng)?;
        Ok((ExternallySigned(bundle), meta))
    }
}

/// Authorization of a bundle that is not signed yet: only its effects, which
/// are what its signatures sign
#[derive(Clone, Copy, Debug)]
pub struct Effects;

impl orchard::bundle::Authorization for Effects {
    type Anchor = orchard::Anchor;
    type SpendAuth = ();
}

#[derive(Debug, Error)]
pub enum ExternalSigningError {
    #[error("the bundle has no actions")]
    NoActions,
    #[error("the bundle's anchor and the Merkle paths of its spends are unset")]
    AnchorDeferred,
    #[error("the bundle's anchor is set already")]
    AnchorSet,
    #[error("cannot extract the bundle: {0:?}")]
    Extract(orchard::pczt::TxExtractorError),
    #[error("cannot finalize the bundle's outputs: {0:?}")]
    FinalizeIo(orchard::pczt::IoFinalizerError),
    #[error("cannot create the proof: {0:?}")]
    Prove(orchard::pczt::ProverError),
    #[error("no spend at action {0} needs a signature")]
    NoSuchSpend(usize),
    #[error("no spend at action {0} needs a Merkle path")]
    NoSuchWitness(usize),
    #[error("invalid signature for action {0}")]
    Signature(usize),
    #[error("spends are not signed")]
    Unsigned,
}

/// A spend that waits for its signature
#[derive(Clone, Copy, Debug)]
pub struct SigningRequest {
    /// Position of the action in the bundle
    pub action: usize,
    /// The spend authorization randomizer `α`, a little-endian Pallas scalar.
    /// The signature must verify under `rk = ak + [α]G`.
    pub alpha: [u8; 32],
    /// The randomized key `rk` that the signature must verify under
    pub rk: [u8; 32],
}

/// A bundle whose spends are signed elsewhere. Its dummy spends are signed
/// by [`Self::prepare`]. Its proof is created by [`Self::finish`], after the
/// signatures, so that a bundle from [`Builder::new_anchor_deferred`] can be
/// signed before its anchor is set.
#[derive(Debug)]
pub struct ExternallySigned(orchard::pczt::Bundle);

impl ExternallySigned {
    /// What the signatures sign. The anchor of a bundle whose anchor is
    /// deferred is that of the empty tree here, which does not matter, since
    /// the txid does not hash it.
    pub fn effects(&self) -> Result<Bundle<Effects>, ExternalSigningError> {
        let bundle = self
            .0
            .extract_effects::<i64>()
            .map_err(ExternalSigningError::Extract)?
            .ok_or(ExternalSigningError::NoActions)?;
        bundle
            .try_map_authorization_with_anchor(
                &mut (),
                |_, anchor| {
                    Ok::<_, ExternalSigningError>(
                        anchor.unwrap_or(Anchor::empty_tree().0),
                    )
                },
                |_, _, ()| Ok(()),
                |_, _| Ok(Effects),
            )
            .map(Bundle)
    }

    /// Sign the dummy spends. `sighash` is what the signatures sign: the
    /// transaction's txid.
    pub fn prepare<R>(
        &mut self,
        sighash: [u8; 32],
        rng: R,
    ) -> Result<(), ExternalSigningError>
    where
        R: CryptoRng,
    {
        self.0
            .finalize_io(sighash, rng)
            .map_err(ExternalSigningError::FinalizeIo)
    }

    /// Spends that still need a signature
    pub fn signing_requests(&self) -> Vec<SigningRequest> {
        use halo2_proofs::pasta::group::ff::PrimeField as _;
        self.0
            .actions()
            .iter()
            .enumerate()
            .filter_map(|(action, pczt_action)| {
                let spend = pczt_action.spend();
                if spend.spend_auth_sig().is_some() {
                    return None;
                }
                let alpha = (*spend.alpha())?;
                Some(SigningRequest {
                    action,
                    alpha: alpha.to_repr(),
                    rk: spend.rk().into(),
                })
            })
            .collect()
    }

    /// Add the signature of a spend, if it is valid for `sighash`
    pub fn apply_signature(
        &mut self,
        action: usize,
        sighash: [u8; 32],
        signature: [u8; 64],
    ) -> Result<(), ExternalSigningError> {
        let pczt_action = self
            .0
            .actions_mut()
            .get_mut(action)
            .ok_or(ExternalSigningError::NoSuchSpend(action))?;
        pczt_action
            .apply_signature(
                sighash,
                redpallas::Signature::<SpendAuth>::from(signature),
            )
            .map_err(|_| ExternalSigningError::Signature(action))
    }

    /// Spends whose Merkle paths are unset: the positions of their actions,
    /// and the nullifiers of the notes that they spend
    pub fn unwitnessed_spends(&self) -> Vec<(usize, Nullifier)> {
        self.0
            .actions()
            .iter()
            .enumerate()
            .filter(|(_, action)| action.spend().witness().is_none())
            .map(|(idx, action)| (idx, (*action.spend().nullifier()).into()))
            .collect()
    }

    /// Set the deferred anchor, and the Merkle paths of the spends under it.
    /// This does not change what the signatures sign.
    pub fn set_witnesses(
        &mut self,
        anchor: Anchor,
        witnesses: Vec<(usize, MerklePath)>,
    ) -> Result<(), ExternalSigningError> {
        let unwitnessed = self.unwitnessed_spends();
        if let Some((action, _)) = witnesses.iter().find(|(action, _)| {
            !unwitnessed.iter().any(|(idx, _)| idx == action)
        }) {
            return Err(ExternalSigningError::NoSuchWitness(*action));
        }
        self.0
            .update_with(|mut updater| {
                updater.set_anchor(anchor.0)?;
                for (action, witness) in witnesses {
                    updater.update_action_with(action, |mut action| {
                        action.set_spend_witness(witness);
                        Ok(())
                    })?;
                }
                Ok(())
            })
            .map_err(|_| ExternalSigningError::AnchorSet)
    }

    /// Create the proof, and the authorized bundle, once every spend is
    /// signed. Takes a while.
    pub fn finish<R>(
        mut self,
        sighash: [u8; 32],
        mut rng: R,
    ) -> Result<Bundle<Authorized>, ExternalSigningError>
    where
        R: CryptoRng,
    {
        if !self.signing_requests().is_empty() {
            return Err(ExternalSigningError::Unsigned);
        }
        if self.0.anchor().is_none() {
            return Err(ExternalSigningError::AnchorDeferred);
        }
        if self.0.zkproof().is_none() {
            self.0
                .create_proof(&PROVING_KEY, &mut rng)
                .map_err(ExternalSigningError::Prove)?;
        }
        let bundle = self
            .0
            .extract::<i64>()
            .map_err(|err| match err {
                orchard::pczt::TxExtractorError::MissingSpendAuthSig => {
                    ExternalSigningError::Unsigned
                }
                err => ExternalSigningError::Extract(err),
            })?
            .ok_or(ExternalSigningError::NoActions)?
            .apply_binding_signature(sighash, rng)
            .ok_or(ExternalSigningError::Unsigned)?;
        Ok(Bundle(bundle).wrap())
    }
}

#[derive(Debug, Error)]
pub enum FrontierErrorInner {
    #[error("Position mismatch: expected {expected_ommers} ommers")]
    PositionMismatch { expected_ommers: u8 },
    #[error("Max depth exceeded (depth: {depth})")]
    MaxDepthExceeded { depth: u8 },
}

#[derive(Debug, Error)]
#[error("Frontier error")]
pub struct FrontierError(FrontierErrorInner);

impl From<incrementalmerkletree::frontier::FrontierError> for FrontierError {
    fn from(err: incrementalmerkletree::frontier::FrontierError) -> Self {
        use incrementalmerkletree::frontier;
        match err {
            frontier::FrontierError::PositionMismatch { expected_ommers } => {
                Self(FrontierErrorInner::PositionMismatch { expected_ommers })
            }
            frontier::FrontierError::MaxDepthExceeded { depth } => {
                Self(FrontierErrorInner::MaxDepthExceeded { depth })
            }
        }
    }
}

/// Serde representation for [`NonEmptyFrontier`]
#[serde_as]
#[derive(Deserialize, Serialize)]
#[serde(bound(deserialize = "
    O::Value<MerkleHashOrchard>: Deserialize<'de>,
"))]
struct NonEmptyFrontierRepr<'a, O>
where
    O: SliceOwnership<'a>,
{
    #[serde_as(as = "FromInto<u64>")]
    position: Position,
    leaf: MerkleHashOrchard,
    #[serde_as(as = "SerializeBorrow<[MerkleHashOrchard]>")]
    ommers: O::Value<MerkleHashOrchard>,
}

impl<'a> From<&'a frontier::NonEmptyFrontier<MerkleHashOrchard>>
    for NonEmptyFrontierRepr<'a, Borrowed<'a>>
{
    fn from(
        frontier: &'a frontier::NonEmptyFrontier<MerkleHashOrchard>,
    ) -> Self {
        Self {
            position: frontier.position(),
            leaf: *frontier.leaf(),
            ommers: frontier.ommers(),
        }
    }
}

/// Non-empty Orchard frontier
#[derive(Clone, Deserialize, TransparentWrapper)]
#[repr(transparent)]
#[serde(try_from = "NonEmptyFrontierRepr<'_, OwnedVec>")]
pub struct NonEmptyFrontier(frontier::NonEmptyFrontier<MerkleHashOrchard>);

impl<'a> From<&'a NonEmptyFrontier> for NonEmptyFrontierRepr<'a, Borrowed<'a>> {
    fn from(frontier: &'a NonEmptyFrontier) -> Self {
        (&frontier.0).into()
    }
}

impl TryFrom<NonEmptyFrontierRepr<'_, OwnedVec>> for NonEmptyFrontier {
    type Error = FrontierError;

    fn try_from(
        repr: NonEmptyFrontierRepr<'_, OwnedVec>,
    ) -> Result<Self, Self::Error> {
        match frontier::NonEmptyFrontier::from_parts(
            repr.position,
            repr.leaf,
            repr.ommers,
        ) {
            Ok(inner) => Ok(Self(inner)),
            Err(err) => Err(FrontierError::from(err)),
        }
    }
}

impl Serialize for NonEmptyFrontier {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr = NonEmptyFrontierRepr::from(self);
        repr.serialize(serializer)
    }
}

/// Serde representation for [`Frontier`]
type FrontierRepr<'a, O> = Option<NonEmptyFrontierRepr<'a, O>>;

/// Orchard frontier
#[derive(Clone, Debug, Deserialize)]
#[repr(transparent)]
#[serde(try_from = "FrontierRepr<'_, OwnedVec>")]
pub struct Frontier(
    frontier::Frontier<
        MerkleHashOrchard,
        { orchard::NOTE_COMMITMENT_TREE_DEPTH as u8 },
    >,
);

impl Frontier {
    pub fn empty() -> Self {
        Self(frontier::Frontier::empty())
    }

    pub fn value(&self) -> Option<&NonEmptyFrontier> {
        self.0.value().map(NonEmptyFrontier::wrap_ref)
    }

    /// Consumes this wrapper and returns the underlying
    // [`Option<NonEmptyFrontier>`].
    pub fn take(self) -> Option<NonEmptyFrontier> {
        self.0.take().map(NonEmptyFrontier)
    }

    pub fn root(&self) -> MerkleHashOrchard {
        self.0.root()
    }

    /// Appends a new commitment to the frontier at the next available slot.
    /// Returns `true` if successful and `false` if the frontier would exceed
    /// the maximum allowed depth.
    pub fn append(&mut self, cmx: &ExtractedNoteCommitment) -> bool {
        self.0.append(MerkleHashOrchard::from_cmx(&cmx.0))
    }
}

impl TryFrom<NonEmptyFrontier> for Frontier {
    type Error = FrontierError;

    fn try_from(non_empty: NonEmptyFrontier) -> Result<Self, Self::Error> {
        match non_empty.0.try_into() {
            Ok(frontier) => Ok(Self(frontier)),
            Err(err) => Err(err.into()),
        }
    }
}

impl TryFrom<FrontierRepr<'_, OwnedVec>> for Frontier {
    type Error = FrontierError;

    fn try_from(repr: FrontierRepr<'_, OwnedVec>) -> Result<Self, Self::Error> {
        let Some(repr) = repr else {
            return Ok(Self(frontier::Frontier::empty()));
        };
        let non_empty = NonEmptyFrontier::try_from(repr)?;
        non_empty.try_into()
    }
}

impl Serialize for Frontier {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let repr: FrontierRepr<Borrowed<'_>> =
            self.0.value().map(NonEmptyFrontierRepr::from);
        repr.serialize(serializer)
    }
}

#[cfg(test)]
mod spend_auth_tests {
    use super::*;
    use crate::{
        AuthorizationError, ScrupleAddress, Transaction, Withdrawal,
        authorization,
    };
    use incrementalmerkletree::{Hashable, Level};
    use rand::SeedableRng;

    /// Forge a note owned by a fresh key, plus a one-leaf merkle path + anchor.
    fn forge_spend<R>(
        rng: &mut R,
    ) -> (
        FullViewingKey,
        SpendAuthorizingKey,
        orchard::Note,
        MerklePath,
        Anchor,
    )
    where
        R: CryptoRng,
    {
        let sk = loop {
            let mut b = [0u8; 32];
            rand_core::Rng::fill_bytes(rng, &mut b);
            if let Some(sk) = SpendingKey::from_bytes(b).into_option() {
                break sk;
            }
        };
        let fvk = FullViewingKey::from(&sk);
        let ask = SpendAuthorizingKey::from(&sk);
        let recipient = fvk.address_at(0u32, Scope::External);
        let rho = loop {
            let mut b = [0u8; 32];
            rand_core::Rng::fill_bytes(rng, &mut b);
            if let Some(r) = orchard::note::Rho::from_bytes(&b).into_option() {
                break r;
            }
        };
        let rseed = loop {
            let mut b = [0u8; 32];
            rand_core::Rng::fill_bytes(rng, &mut b);
            if let Some(s) =
                orchard::note::RandomSeed::from_bytes(b, &rho).into_option()
            {
                break s;
            }
        };
        let note = orchard::Note::from_parts(
            recipient,
            NoteValue::from_raw(1000),
            rho,
            rseed,
            BUNDLE_VERSION.note_version(),
        )
        .into_option()
        .unwrap();
        let cmx: orchard::note::ExtractedNoteCommitment =
            note.commitment().into();
        let auth_path: [MerkleHashOrchard; 32] = std::array::from_fn(|i| {
            <MerkleHashOrchard as Hashable>::empty_root(Level::from(i as u8))
        });
        let path = MerklePath::from_parts(0, auth_path);
        let anchor = Anchor::wrap(path.root(cmx));
        (fvk, ask, note, path, anchor)
    }

    fn withdrawal() -> Withdrawal {
        Withdrawal {
            receiver: ScrupleAddress {
                version: 1,
                hash: [5; 32],
            },
            payout: Amount::from_grains(900),
        }
    }

    /// Build a fully valid, signed shielded-spend transaction.
    fn signed_tx<R>(mut rng: R) -> Transaction
    where
        R: CryptoRng,
    {
        let (fvk, ask, note, path, anchor) = forge_spend(&mut rng);
        let mut builder =
            Builder::new(BundleFlags::ENABLED, false, anchor).unwrap();
        builder
            .add_spend(fvk.clone(), Note::wrap(note), path)
            .unwrap();
        let out_addr = Address::wrap(fvk.address_at(1u32, Scope::External));
        builder
            .add_output(out_addr, NoteValue::from_raw(0))
            .unwrap();
        let (unauth, _meta) = builder.build(&mut rng).unwrap().unwrap();
        let proven = unauth.create_proof(&mut rng).unwrap();
        let tx = Transaction {
            orchard_bundle: proven,
            withdrawal: Some(withdrawal()),
            program: Vec::new(),
            payload: Vec::new(),
        };
        authorization::sign_transaction(rng, &[ask], tx).unwrap()
    }

    /// A correctly signed shielded spend passes spend-auth verification.
    #[test]
    fn valid_spend_auth_accepted() {
        let mut rng = rand::rngs::ChaCha20Rng::from_rng(&mut rand::rng());
        let tx = signed_tx(&mut rng);
        let txid = tx.txid();
        tx.orchard_bundle
            .verify_spend_auth_signatures(txid.as_slice())
            .unwrap();
        tx.orchard_bundle.verify_proof().unwrap();
        authorization::verify_transaction(&tx).unwrap();
        // Spends 1000, withdraws 900
        assert_eq!(tx.get_fee().unwrap(), Amount::from_grains(100));
        // The encoding round trips
        let decoded: Transaction =
            serde_json::from_str(&serde_json::to_string(&tx).unwrap()).unwrap();
        assert_eq!(decoded.txid(), txid);
        authorization::verify_transaction(&decoded).unwrap();
    }

    /// An action takes up 212 bytes besides its signature, and its note can
    /// still be read after it was transmitted
    #[test]
    fn only_compact_ciphertexts_are_transmitted() {
        let mut rng = rand::rngs::ChaCha20Rng::from_rng(&mut rand::rng());
        let (fvk, ask, note, path, anchor) = forge_spend(&mut rng);
        let mut builder =
            Builder::new(BundleFlags::ENABLED, false, anchor).unwrap();
        builder
            .add_spend(fvk.clone(), Note::wrap(note), path)
            .unwrap();
        let recipient = Address::wrap(fvk.address_at(1u32, Scope::External));
        builder
            .add_output(recipient, NoteValue::from_raw(1000))
            .unwrap();
        let (bundle, _) = builder.build(&mut rng).unwrap().unwrap();
        let tx = Transaction {
            orchard_bundle: bundle.create_proof(&mut rng).unwrap(),
            withdrawal: None,
            program: Vec::new(),
            payload: Vec::new(),
        };
        let tx = authorization::sign_transaction(rng, &[ask], tx).unwrap();
        let bundle = &tx.orchard_bundle;
        assert_eq!(bundle.actions().len(), 2);
        let mut without_auth = Vec::new();
        bundle
            .borsh_serialize_without_auth(&mut without_auth)
            .unwrap();
        // Flags and balance, but not the anchor
        assert_eq!(without_auth.len(), 2 * 212 + 1 + 8);

        let decoded: Transaction =
            serde_json::from_str(&serde_json::to_string(&tx).unwrap()).unwrap();
        assert_eq!(decoded.txid(), tx.txid());
        assert_eq!(
            decoded.compute_authorized_hash(),
            tx.compute_authorized_hash()
        );
        let ivk = fvk.to_ivk(Scope::External);
        for tx in [&tx, &decoded] {
            let notes = tx
                .orchard_bundle
                .decrypt_outputs_with_keys(std::slice::from_ref(&ivk));
            let [(idx, note)] = &notes[..] else {
                panic!("expected a single note")
            };
            assert_eq!(note.value(), Amount::from_grains(1000));
            assert_eq!(note.recipient(), recipient);
            assert_eq!(
                note.cmx().0.to_bytes(),
                tx.orchard_bundle.actions()[*idx].cmx().0.to_bytes()
            );
        }
    }

    /// The signatures cover the withdrawal, so nobody who relays a
    /// transaction can redirect it or change its payout.
    #[test]
    fn withdrawal_cannot_be_tampered_with() {
        let mut rng = rand::rngs::ChaCha20Rng::from_rng(&mut rand::rng());
        let tx = signed_tx(&mut rng);
        let mut redirected = withdrawal();
        redirected.receiver.hash = [6; 32];
        let mut reduced = withdrawal();
        reduced.payout = Amount::from_grains(899);
        for tampered in [Some(redirected), Some(reduced), None] {
            let tx = Transaction {
                orchard_bundle: tx.orchard_bundle.clone(),
                withdrawal: tampered,
                program: Vec::new(),
                payload: Vec::new(),
            };
            assert!(matches!(
                authorization::verify_transaction(&tx),
                Err(AuthorizationError::OrchardSignature(_))
            ));
        }
    }

    /// The signatures cover the program, but not the payload, which can
    /// reveal what was unknown when signing.
    #[test]
    fn program_is_signed_payload_is_not() {
        let mut rng = rand::rngs::ChaCha20Rng::from_rng(&mut rand::rng());
        let tx = signed_tx(&mut rng);
        let with_program = Transaction {
            program: vec![crate::program::OP_SHA256],
            ..tx.clone()
        };
        assert!(matches!(
            authorization::verify_transaction(&with_program),
            Err(AuthorizationError::OrchardSignature(_))
        ));
        let with_payload = Transaction {
            payload: vec![vec![7; 32]],
            ..tx.clone()
        };
        assert_eq!(with_payload.txid(), tx.txid());
        authorization::verify_transaction(&with_payload).unwrap();
    }

    /// A spend with a forged/invalid spend-auth signature is rejected, even
    /// though the binding signature and the proof are still valid.
    #[test]
    fn invalid_spend_auth_rejected() {
        let mut rng = rand::rngs::ChaCha20Rng::from_rng(&mut rand::rng());
        let tx = signed_tx(&mut rng);
        let txid = tx.txid();
        let sighash = txid.0;

        // Replace the first action's spend-auth signature with a signature from
        // an unrelated key. This does not change the txid (which excludes
        // authorizations), the binding signature, or the proof.
        let raw = tx.orchard_bundle.0;
        let bogus_sk = loop {
            let mut b = [0u8; 32];
            rand::Rng::fill_bytes(&mut rng, &mut b);
            if let Ok(k) = redpallas::SigningKey::<SpendAuth>::try_from(b) {
                break k;
            }
        };
        let bogus = Signature::wrap(bogus_sk.sign(rng, &sighash));
        let mut new_actions: Vec<orchard::Action<Signature<SpendAuth>>> = raw
            .actions()
            .iter()
            .enumerate()
            .map(|(i, a)| {
                let auth = if i == 0 {
                    bogus.clone()
                } else {
                    a.authorization().clone()
                };
                orchard::Action::from_parts(
                    *a.nullifier(),
                    a.rk().clone(),
                    *a.cmx(),
                    a.encrypted_note().clone(),
                    a.cv_net().clone(),
                    auth,
                )
                .unwrap()
            })
            .collect();
        let head = new_actions.remove(0);
        let actions = NonEmpty {
            head,
            tail: new_actions,
        };
        let tampered = Bundle(
            Authorized::bundle_from_parts(
                actions,
                *raw.flags(),
                *raw.value_balance(),
                *raw.anchor(),
                raw.authorization().clone(),
            )
            .unwrap(),
        );

        let tampered_tx = Transaction {
            orchard_bundle: tampered,
            withdrawal: tx.withdrawal,
            program: tx.program.clone(),
            payload: tx.payload.clone(),
        };
        // Same txid, valid binding signature, valid proof.
        assert_eq!(tampered_tx.txid().0, sighash);
        let bundle = &tampered_tx.orchard_bundle;
        bundle.verify_proof().unwrap();
        let bvk = bundle.binding_validating_key();
        bvk.verify(
            tampered_tx.txid().as_slice(),
            bundle.authorization().binding_signature(),
        )
        .unwrap();
        // Only spend-auth verification catches it.
        assert!(
            bundle
                .verify_spend_auth_signatures(tampered_tx.txid().as_slice())
                .is_err()
        );
        assert!(matches!(
            authorization::verify_transaction(&tampered_tx),
            Err(AuthorizationError::OrchardSignature(_))
        ));
    }

    /// A coinbase bundle creates value, and cannot be reused in another block
    #[test]
    fn coinbase_is_bound_to_its_block() {
        let mut rng = rand::rngs::ChaCha20Rng::from_rng(&mut rand::rng());
        let (fvk, _, _, _, _) = forge_spend(&mut rng);
        let mut builder = Builder::new_coinbase().unwrap();
        builder
            .add_output(
                Address::wrap(fvk.address_at(0u32, Scope::External)),
                NoteValue::from_raw(70),
            )
            .unwrap();
        let (bundle, _) = builder.build(&mut rng).unwrap().unwrap();
        let bundle = bundle.create_proof(&mut rng).unwrap();
        let parent = Some(crate::BlockHash([1; 32]));
        let sighash = crate::Coinbase::sighash(3, parent, &bundle);
        let coinbase = crate::Coinbase {
            orchard_bundle: Some(
                bundle.apply_signatures(&mut rng, sighash, &[]).unwrap(),
            ),
        };
        assert_eq!(coinbase.value(), Some(Amount::from_grains(70)));
        authorization::verify_coinbase(3, parent, &coinbase).unwrap();
        for (height, parent) in
            [(4, parent), (3, None), (3, Some(crate::BlockHash([2; 32])))]
        {
            assert!(
                authorization::verify_coinbase(height, parent, &coinbase)
                    .is_err()
            );
        }
        // Only the recipient can read the note
        let bundle = coinbase.orchard_bundle.as_ref().unwrap();
        let ivk = fvk.to_ivk(Scope::External);
        assert_eq!(bundle.decrypt_outputs_with_keys(&[ivk]).len(), 1);
        let other =
            FullViewingKey::from(&SpendingKey::from_bytes([9; 32]).unwrap());
        assert!(
            bundle
                .decrypt_outputs_with_keys(&[other.to_ivk(Scope::External)])
                .is_empty()
        );
    }
}
