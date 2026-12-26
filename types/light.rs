//! What a node and the light wallets that it serves say to each other over HTTP.
//!
//! The node sends the same thing to everybody: compact blocks, which hold just
//! enough for a wallet to find its own notes by trial decryption. It never
//! learns addresses, viewing keys or balances.
//!
//! Bodies are postcard, except for `/v1/info`, `/v1/status` and errors, which
//! are JSON so that they can be read with curl, and by other versions.

use ::orchard::note_encryption;
use bytemuck::TransparentWrapper as _;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use zcash_note_encryption::EphemeralKeyBytes;

use crate::{
    Amount, BlockHash, Transaction, Txid,
    orchard::{self as types_orchard, Anchor, Frontier},
};

/// Changes whenever old wallets can no longer talk to the node
pub const API_VERSION: u32 = 4;

/// Most blocks in a response to `/v1/blocks`
pub const MAX_BLOCKS: u32 = 1000;

pub mod path {
    /// GET, JSON [`Info`](crate::light::Info)
    pub const INFO: &str = "/v1/info";
    /// GET `?after=<revision>`, JSON [`Status`](crate::light::Status).
    /// Waits for up to half a minute until the revision is a different one.
    pub const STATUS: &str = "/v1/status";
    /// GET `?from=<height>&limit=<n>`, a list of
    /// [`CompactBlock`](crate::light::CompactBlock)s
    pub const BLOCKS: &str = "/v1/blocks";
    /// GET, a list of [`CompactTx`](crate::light::CompactTx)s
    pub const MEMPOOL: &str = "/v1/mempool";
    /// GET `?height=<n>` or `?time=<unix>`, a
    /// [`TreeState`](crate::light::TreeState) that is not after it, if any
    pub const TREE: &str = "/v1/tree";
    /// POST a transaction
    pub const SUBMIT: &str = "/v1/submit";
}

pub fn encode<T: Serialize>(value: &T) -> Vec<u8> {
    postcard::to_allocvec(value).expect("these types can always be encoded")
}

pub fn decode<T: DeserializeOwned>(bytes: &[u8]) -> postcard::Result<T> {
    postcard::from_bytes(bytes)
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Info {
    pub api_version: u32,
    /// Hex. Derived from scruple's genesis block and the slot. A wallet stays
    /// with the first chain that it was used with.
    pub chain_id: String,
    /// `mainnet`, `testnet` or `devnet`
    pub network: String,
    /// Drivechain slot of scruple that this chain is pegged to
    pub slot: u8,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Tip {
    pub height: u32,
    pub hash: BlockHash,
    pub time: u64,
}

#[derive(
    Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize,
)]
pub struct Status {
    /// Different whenever the tip or the mempool changed
    pub revision: u64,
    pub tip: Option<Tip>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CompactAction {
    nullifier: [u8; 32],
    cmx: [u8; 32],
    ephemeral_key: [u8; 32],
    /// The 52 bytes that hold the note. Serde has no longer arrays than 32.
    ciphertext: ([u8; 32], [u8; 20]),
}

impl CompactAction {
    fn new<A>(action: &types_orchard::Action<A>) -> Self {
        let encrypted = types_orchard::TransmittedNoteCiphertext::peel_ref(
            action.encrypted_note(),
        );
        let ciphertext = &encrypted.enc_ciphertext.0;
        Self {
            nullifier: types_orchard::Nullifier::peel_ref(action.nullifier())
                .to_bytes(),
            cmx: action.cmx().0.to_bytes(),
            ephemeral_key: encrypted.epk_bytes,
            ciphertext: (
                ciphertext[..32].try_into().unwrap(),
                ciphertext[32..52].try_into().unwrap(),
            ),
        }
    }

    pub fn from_bundle(
        bundle: &types_orchard::Bundle<types_orchard::Authorized>,
    ) -> Vec<Self> {
        bundle.actions().iter().map(Self::new).collect()
    }

    /// `None` if the node sent something that is not a field element
    pub fn parse(&self) -> Option<note_encryption::CompactAction> {
        let mut ciphertext = [0; 52];
        ciphertext[..32].copy_from_slice(&self.ciphertext.0);
        ciphertext[32..].copy_from_slice(&self.ciphertext.1);
        Some(note_encryption::CompactAction::from_parts(
            ::orchard::note::Nullifier::from_bytes(&self.nullifier)
                .into_option()?,
            ::orchard::note::ExtractedNoteCommitment::from_bytes(&self.cmx)
                .into_option()?,
            EphemeralKeyBytes(self.ephemeral_key),
            ciphertext,
        ))
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CompactTx {
    pub txid: Txid,
    /// Fees are public
    pub fee: Amount,
    pub actions: Vec<CompactAction>,
}

impl CompactTx {
    pub fn new(transaction: &Transaction) -> Self {
        Self {
            txid: transaction.txid(),
            fee: transaction.get_fee().unwrap_or(Amount::ZERO),
            actions: CompactAction::from_bundle(&transaction.orchard_bundle),
        }
    }
}

/// Notes are appended to the tree in this order: pegged, coinbase, transactions
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct CompactBlock {
    pub height: u32,
    pub hash: BlockHash,
    pub prev_hash: Option<BlockHash>,
    pub time: u64,
    /// Root of the note commitment tree after this block
    pub orchard_root: Anchor,
    /// Commitments of notes that came from scruple. Wallets do not look for
    /// their own ones there, but the tree cannot be computed without them.
    pub pegged: Vec<[u8; 32]>,
    pub coinbase: Vec<CompactAction>,
    pub transactions: Vec<CompactTx>,
}

/// The note commitment tree after a block. A wallet that starts here does not
/// need any earlier block.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct TreeState {
    pub height: u32,
    pub hash: BlockHash,
    pub time: u64,
    pub frontier: Frontier,
}
