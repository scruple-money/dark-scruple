//! Blocks

use borsh::BorshSerialize;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;

use crate::{
    Amount,
    hashes::{self, BlockHash, Hash, HeaderHash, MainBlockHash, MerkleRoot},
    orchard,
    transaction::Transaction,
};

/// Reference to a scruple block
#[derive(
    BorshSerialize,
    Clone,
    Copy,
    Debug,
    Default,
    Deserialize,
    Eq,
    Hash,
    PartialEq,
    Serialize,
    ToSchema,
)]
pub struct MainRef {
    pub height: u64,
    pub hash: MainBlockHash,
}

#[derive(
    BorshSerialize,
    Clone,
    Debug,
    Deserialize,
    Eq,
    PartialEq,
    Serialize,
    ToSchema,
)]
pub struct Header {
    pub height: u32,
    pub prev_side_hash: Option<BlockHash>,
    /// The scruple block that this block's deposits and settled withdrawals
    /// are read up to
    pub main_ref: MainRef,
    /// When the block was built, according to its miner. It must be later than
    /// the median of its ancestors' times, and not too far in the future.
    pub time: u64,
    /// Proof-of-work target, in compact form
    pub bits: u32,
    pub merkle_root: MerkleRoot,
    /// Root of the note commitment tree after this block
    #[schema(value_type = String)]
    pub orchard_root: orchard::Anchor,
}

impl Header {
    /// What a scruple coinbase commits to. It cannot cover the proof of work,
    /// which does not exist yet, so it must not be used to refer to a block.
    /// See [`Header::block_hash`].
    pub fn hash(&self) -> HeaderHash {
        const DOMAIN: &[u8] = b"dark-scruple-header-v1";
        hashes::hash(&(DOMAIN, self)).into()
    }

    /// The hash of the block that consists of this header and a proof of work.
    ///
    /// It covers the scruple header that was mined, so it is unknown until
    /// then. A block refers to its parent by this hash, so mining it can only
    /// start after the parent was mined. Otherwise, someone could prepare a
    /// long chain, commit to all of its blocks at once, and have a single
    /// proof of work count for each of them.
    pub fn block_hash(&self, aux_proof: &AuxProof) -> BlockHash {
        const DOMAIN: &[u8] = b"dark-scruple-block-v1";
        hashes::hash(&(DOMAIN, self.hash(), aux_proof.0.header.block_hash()))
            .into()
    }
}

/// Creates the miner's reward, which consists of the block's fees; there is
/// no subsidy, so the supply always matches the deposits.
///
/// The reward is paid to a shielded output, so that only the amount of fees
/// is visible, and not who mined the block.
#[derive(
    BorshSerialize, Clone, Debug, Default, Deserialize, Serialize, ToSchema,
)]
pub struct Coinbase {
    /// `None` if the miner does not claim any fees
    #[schema(value_type = Option<Object>)]
    pub orchard_bundle: Option<orchard::Bundle<orchard::Authorized>>,
}

impl Coinbase {
    /// The message signed by a coinbase bundle's signatures.
    /// Covering the parent block keeps a coinbase from being reused.
    pub fn sighash<Auth>(
        height: u32,
        prev_side_hash: Option<BlockHash>,
        bundle: &orchard::Bundle<Auth>,
    ) -> Hash
    where
        Auth: orchard::BundleAuthorization,
    {
        const DOMAIN: &[u8] = b"dark-scruple-coinbase-v1";
        hashes::hash(&(
            DOMAIN,
            height,
            prev_side_hash,
            orchard::BorshSerializeWithoutAuth::wrap_ref(bundle),
        ))
    }

    /// Value created by the coinbase.
    /// `None` if it destroys value instead.
    pub fn value(&self) -> Option<Amount> {
        match &self.orchard_bundle {
            None => Some(Amount::ZERO),
            Some(bundle) => bundle
                .value_balance()
                .checked_neg()
                .and_then(|value| u64::try_from(value).ok())
                .map(Amount::from_grains),
        }
    }
}

#[derive(
    BorshSerialize, Clone, Debug, Default, Deserialize, Serialize, ToSchema,
)]
pub struct Body {
    pub coinbase: Coinbase,
    pub transactions: Vec<Transaction>,
}

impl Body {
    /// Commits to the whole body, including proofs and signatures, so that a
    /// block hash identifies exactly one body.
    pub fn compute_merkle_root(&self) -> MerkleRoot {
        const COINBASE_DOMAIN: &[u8] = b"dark-scruple-coinbase-leaf-v1";
        let Self {
            coinbase,
            transactions,
        } = self;
        let leaves: Vec<Hash> =
            std::iter::once(hashes::hash(&(COINBASE_DOMAIN, coinbase)))
                .chain(
                    transactions
                        .iter()
                        .map(Transaction::compute_authorized_hash),
                )
                .collect();
        // Duplicating the last leaf of an odd level makes roots ambiguous,
        // so commit to the number of leaves as well
        let root = scruple::crypto::merkle_root(&leaves);
        hashes::hash(&(leaves.len() as u64, root)).into()
    }

    /// Size in the canonical encoding
    pub fn canonical_size(&self) -> borsh::io::Result<usize> {
        borsh::object_length(self)
    }

    /// Every bundle, in the order in which their notes are appended to the
    /// note commitment tree
    pub fn bundles(
        &self,
    ) -> impl DoubleEndedIterator<Item = &orchard::Bundle<orchard::Authorized>>
    {
        self.coinbase
            .orchard_bundle
            .iter()
            .chain(self.transactions.iter().map(|tx| &tx.orchard_bundle))
    }
}

/// Proof that scruple work was spent on a block
#[derive(Clone, Debug, Eq, PartialEq, ToSchema)]
#[repr(transparent)]
#[schema(value_type = String)]
pub struct AuxProof(pub scruple::mergemine::AuxProof);

impl<'de> Deserialize<'de> for AuxProof {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let bytes: Vec<u8> = if deserializer.is_human_readable() {
            const_hex::serde::deserialize(deserializer)?
        } else {
            <serde_with::Bytes as serde_with::DeserializeAs<'de, _>>::deserialize_as(deserializer)?
        };
        scruple::mergemine::AuxProof::from_bytes(&bytes)
            .map(Self)
            .map_err(<D::Error as serde::de::Error>::custom)
    }
}

impl Serialize for AuxProof {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let bytes = self.0.to_bytes();
        if serializer.is_human_readable() {
            const_hex::serde::serialize(bytes, serializer)
        } else {
            serializer.serialize_bytes(&bytes)
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, ToSchema)]
pub struct Block {
    pub header: Header,
    #[schema(value_type = String)]
    pub aux_proof: AuxProof,
    pub body: Body,
}

impl Block {
    pub fn hash(&self) -> BlockHash {
        self.header.block_hash(&self.aux_proof)
    }
}
