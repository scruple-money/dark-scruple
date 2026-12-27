//! Shielded wallet.
//!
//! Keys are derived as in ZIP 32. Account 0 receives payments, change and
//! mining rewards. Every deposit address belongs to an account of its own:
//! scruple can only carry the `pk_d` of an address, so two deposit addresses
//! of the same account would be identical.

use std::{collections::HashSet, path::Path, rc::Rc, sync::Arc};

use fallible_iterator::FallibleIterator as _;
use futures::{Stream, StreamExt as _};
use heed::{
    byteorder::BigEndian,
    types::{Bytes, SerdeBincode, U8, U32},
};
use incrementalmerkletree::{Position, Retention};
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sneed::UnitKey;
use tokio_stream::{StreamMap, wrappers::WatchStream};

use crate::{
    db::{IncompatibleVersion, MIN_DB_VERSION, MIN_WALLET_DB_VERSION},
    types::{
        Amount, AmountOverflowError, BlockHash, DepositAddress, Hash,
        Transaction, Txid, UnsignedTransaction, VERSION, Version, Withdrawal,
        authorization,
        orchard::{self, ShardTree, ShardTreeDb, ShardTreeDbTxn},
        wallet::Balance,
    },
    util::Watchable,
};

pub mod error;
pub mod source;
pub use error::Error;
pub use source::{Source, WalletBlock};

#[cfg(test)]
mod htlc_tests;
#[cfg(test)]
mod tests;

/// Number of unused deposit addresses to watch, so that deposits are found
/// after restoring a wallet from its seed
const DEPOSIT_LOOKAHEAD: u32 = 20;

/// ZIP 32 coin type ("THOR")
const COIN_TYPE: u32 = 0x5448_4f52;

/// Receives everything but deposits
const MAIN_ACCOUNT: u32 = 0;

/// Marker type for Wallet Env
pub struct WalletEnv;

type DatabaseUnique<KC, DC> = sneed::DatabaseUnique<KC, DC, WalletEnv>;
type Env = sneed::Env<heed::WithoutTls, WalletEnv>;
type RoTxn<'a> = sneed::RoTxn<'a, heed::AnyTls, WalletEnv>;
type RwTxn<'a> = sneed::RwTxn<'a, WalletEnv>;

/// What created a note
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum NoteOrigin {
    Coinbase(BlockHash),
    Deposit(DepositAddress),
    Transaction(Txid),
}

/// A note that is included in a block
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WalletNote {
    pub note: orchard::Note,
    pub origin: NoteOrigin,
    /// Height of the block that created the note
    pub height: u32,
    account: u32,
    /// Position in the note commitment tree
    position: orchard::PositionWrapper,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct SpentNote {
    note: WalletNote,
    /// Height of the block that spent the note
    spent_height: u32,
}

/// A note that is created by a transaction in the mempool
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct UnconfirmedNote {
    pub note: orchard::Note,
    pub txid: Txid,
}

/// A shielded payment
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Payment {
    pub address: orchard::Address,
    pub value: Amount,
}

struct SelectedNotes {
    total: Amount,
    anchor: orchard::Anchor,
    notes: Vec<(WalletNote, orchard::MerklePath)>,
}

/// Keys that find notes of the main account
struct ViewingKeys {
    fvk: orchard::FullViewingKey,
    ivks: [orchard::IncomingViewingKey; 2],
}

#[derive(Clone)]
pub struct Wallet {
    env: Env,
    // Seed is always [u8; 64], but due to serde not implementing serialize
    // for [T; 64], use heed's `Bytes`
    // TODO: Don't store the seed in plaintext.
    seed: DatabaseUnique<U8, Bytes>,
    /// Instead of a seed: the full viewing key of a watch-only wallet, whose
    /// spends are signed elsewhere, such as by FROST signers
    full_viewing_key: DatabaseUnique<UnitKey, Bytes>,
    /// Diversified addresses of the main account that were given out
    addresses: DatabaseUnique<U32<BigEndian>, SerdeBincode<orchard::Address>>,
    /// Blocks that the wallet is synced to
    blocks: DatabaseUnique<U32<BigEndian>, SerdeBincode<BlockHash>>,
    /// Accounts by the `pk_d` of their deposit address, including those that
    /// were not given out yet
    deposit_accounts: DatabaseUnique<SerdeBincode<Hash>, U32<BigEndian>>,
    /// First account whose deposit address was not given out yet
    next_deposit_account: DatabaseUnique<UnitKey, U32<BigEndian>>,
    note_commitments: ShardTreeDb<WalletEnv>,
    /// Notes that no block has spent
    notes: DatabaseUnique<
        SerdeBincode<orchard::Nullifier>,
        SerdeBincode<WalletNote>,
    >,
    spent_notes: DatabaseUnique<
        SerdeBincode<orchard::Nullifier>,
        SerdeBincode<SpentNote>,
    >,
    /// What the transactions pay that this wallet created. Transactions do not
    /// tell, not even to their sender. `None` if there is no shielded payment.
    payments: DatabaseUnique<SerdeBincode<Txid>, SerdeBincode<Option<Payment>>>,
    /// Notes that are created by transactions in the mempool
    unconfirmed_notes: DatabaseUnique<
        SerdeBincode<orchard::Nullifier>,
        SerdeBincode<UnconfirmedNote>,
    >,
    /// Nullifiers used by transactions in the mempool.
    /// Only contains nullifiers of our own notes.
    unconfirmed_spends:
        DatabaseUnique<SerdeBincode<orchard::Nullifier>, SerdeBincode<Txid>>,
    _version: DatabaseUnique<UnitKey, SerdeBincode<Version>>,
    /// Held while syncing
    sync_lock: Arc<Mutex<()>>,
}

type SharedDbTxn<'a> = Rc<RwLock<Option<ShardTreeDbTxn<'a, WalletEnv>>>>;

impl Wallet {
    pub const NUM_DBS: u32 = ShardTreeDb::<WalletEnv>::NUM_DBS + 12;

    pub fn new(path: &Path) -> Result<Self, Error> {
        std::fs::create_dir_all(path)?;
        // Wallet data includes the BIP39 seed in plaintext today. Restrict the
        // directory so only the node user can read it (best-effort on Unix).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let perms = std::fs::Permissions::from_mode(0o700);
            std::fs::set_permissions(path, perms)?;
        }
        let env = {
            use heed::EnvFlags;
            let mut env_open_options =
                heed::EnvOpenOptions::new().read_txn_without_tls();
            env_open_options
                .map_size(1024 * 1024 * 1024) // 1GB
                .max_dbs(Self::NUM_DBS);
            // Wallet durability flags:
            // - WRITE_MAP reduces copy overhead for writes.
            // - NO_READ_AHEAD improves random access on SSDs.
            //
            // Unlike the node state DB, we deliberately do NOT set NO_SYNC /
            // NO_META_SYNC / MAP_ASYNC here. The wallet stores the BIP39
            // seed, which cannot be reconstructed after a crash; fsync on
            // commit is the correct durability trade-off.
            //
            // TODO: Don't store the seed in plaintext (encrypt at rest).
            #[cfg(not(windows))]
            let durable_flags = EnvFlags::WRITE_MAP | EnvFlags::NO_READ_AHEAD;
            // With WRITE_MAP, LMDB opens no sync handle for the meta page, but
            // a Windows commit without NO_SYNC writes the meta page to it.
            #[cfg(windows)]
            let durable_flags = EnvFlags::empty();
            unsafe { env_open_options.flags(durable_flags) };
            unsafe { Env::open(&env_open_options, path) }?
        };
        let mut rwtxn = env.write_txn()?;
        let version = DatabaseUnique::create(&env, &mut rwtxn, "version")?;
        let old_version = version.try_get(&rwtxn, &())?;
        match old_version {
            Some(version) if version < MIN_WALLET_DB_VERSION => {
                return Err(IncompatibleVersion {
                    version,
                    db_path: env.path().to_path_buf(),
                }
                .into());
            }
            Some(_) => (),
            None => version.put(&mut rwtxn, &(), &*VERSION)?,
        };
        let seed = DatabaseUnique::create(&env, &mut rwtxn, "seed")?;
        let full_viewing_key =
            DatabaseUnique::create(&env, &mut rwtxn, "full_viewing_key")?;
        let addresses = DatabaseUnique::create(&env, &mut rwtxn, "addresses")?;
        let blocks = DatabaseUnique::create(&env, &mut rwtxn, "blocks")?;
        let deposit_accounts =
            DatabaseUnique::create(&env, &mut rwtxn, "deposit_accounts")?;
        let next_deposit_account =
            DatabaseUnique::create(&env, &mut rwtxn, "next_deposit_account")?;
        let note_commitments =
            ShardTreeDb::new(&env, &mut rwtxn, Some("note_commitments"))?;
        let notes = DatabaseUnique::create(&env, &mut rwtxn, "notes")?;
        let spent_notes =
            DatabaseUnique::create(&env, &mut rwtxn, "spent_notes")?;
        let unconfirmed_notes =
            DatabaseUnique::create(&env, &mut rwtxn, "unconfirmed_notes")?;
        let unconfirmed_spends =
            DatabaseUnique::create(&env, &mut rwtxn, "unconfirmed_spends")?;
        let payments = DatabaseUnique::create(&env, &mut rwtxn, "payments")?;
        if old_version.is_some_and(|version| version < MIN_DB_VERSION) {
            // The encoding of notes changed, and the blockchain may have been
            // replaced. Keep the seed and the addresses, and sync again.
            blocks.clear(&mut rwtxn)?;
            notes.clear(&mut rwtxn)?;
            spent_notes.clear(&mut rwtxn)?;
            unconfirmed_notes.clear(&mut rwtxn)?;
            unconfirmed_spends.clear(&mut rwtxn)?;
            version.put(&mut rwtxn, &(), &*VERSION)?;
        }
        rwtxn.commit()?;
        Ok(Self {
            env,
            seed,
            full_viewing_key,
            addresses,
            blocks,
            deposit_accounts,
            next_deposit_account,
            note_commitments,
            notes,
            spent_notes,
            payments,
            unconfirmed_notes,
            unconfirmed_spends,
            _version: version,
            sync_lock: Arc::new(Mutex::new(())),
        })
    }

    pub fn has_seed(&self) -> Result<bool, Error> {
        let rotxn = self.env.read_txn()?;
        Ok(self.seed.contains_key(&rotxn, &0)?)
    }

    /// Whether the wallet has a seed, or the full viewing key of a watch-only
    /// wallet
    pub fn has_keys(&self) -> Result<bool, Error> {
        let rotxn = self.env.read_txn()?;
        Ok(self.seed.contains_key(&rotxn, &0)?
            || self.full_viewing_key.contains_key(&rotxn, &())?)
    }

    /// Make this a watch-only wallet, which finds the notes of `fvk`.
    /// It cannot sign, but creates [`UnsignedTransaction`]s.
    pub fn set_full_viewing_key(
        &self,
        fvk: &orchard::FullViewingKey,
    ) -> Result<(), Error> {
        let mut rwtxn = self.env.write_txn()?;
        if self.seed.contains_key(&rwtxn, &0)? {
            return Err(Error::SeedAlreadyExists);
        }
        let bytes = fvk.to_bytes();
        if let Some(current) = self.full_viewing_key.try_get(&rwtxn, &())? {
            return if current == bytes {
                Ok(())
            } else {
                Err(Error::SeedAlreadyExists)
            };
        }
        self.full_viewing_key.put(&mut rwtxn, &(), &bytes)?;
        rwtxn.commit()?;
        Ok(())
    }

    /// Set the seed, if it does not already exist
    pub fn set_seed(&self, seed: &[u8; 64]) -> Result<(), Error> {
        let mut rwtxn = self.env.write_txn()?;
        if self.full_viewing_key.contains_key(&rwtxn, &())? {
            return Err(Error::SeedAlreadyExists);
        }
        if let Some(current_seed) = self.seed.try_get(&rwtxn, &0)? {
            return if current_seed == seed {
                Ok(())
            } else {
                Err(Error::SeedAlreadyExists)
            };
        }
        self.seed.put(&mut rwtxn, &0, seed)?;
        self.watch_deposit_accounts(&mut rwtxn, MAIN_ACCOUNT + 1)?;
        rwtxn.commit()?;
        Ok(())
    }

    /// Set the seed from a mnemonic seed phrase,
    /// if the seed does not already exist
    pub fn set_seed_from_mnemonic(&self, mnemonic: &str) -> Result<(), Error> {
        let mnemonic = bip39::Mnemonic::from_phrase(
            mnemonic.trim(),
            bip39::Language::English,
        )
        .map_err(Error::ParseMnemonic)?;
        let seed = bip39::Seed::new(&mnemonic, "");
        let seed_bytes: [u8; 64] = seed.as_bytes().try_into().unwrap();
        self.set_seed(&seed_bytes)
    }

    fn get_spending_key(
        &self,
        rotxn: &RoTxn,
        account: u32,
    ) -> Result<orchard::SpendingKey, Error> {
        let seed = self.seed.try_get(rotxn, &0)?.ok_or(Error::NoSeed)?;
        let account = zip32::AccountId::try_from(account)
            .map_err(|_| Error::TooManyAddresses)?;
        Ok(orchard::SpendingKey::from_zip32_seed(
            seed, COIN_TYPE, account,
        )?)
    }

    fn get_full_viewing_key(
        &self,
        rotxn: &RoTxn,
        account: u32,
    ) -> Result<orchard::FullViewingKey, Error> {
        if account == MAIN_ACCOUNT
            && let Some(bytes) = self.full_viewing_key.try_get(rotxn, &())?
        {
            let bytes = <&[u8; 96]>::try_from(bytes)
                .map_err(|_| Error::InvalidFullViewingKey)?;
            return orchard::FullViewingKey::from_bytes(bytes)
                .ok_or(Error::InvalidFullViewingKey);
        }
        self.get_spending_key(rotxn, account)
            .map(|spending_key| orchard::FullViewingKey::from(&spending_key))
    }

    fn get_viewing_keys(&self, rotxn: &RoTxn) -> Result<ViewingKeys, Error> {
        let fvk = self.get_full_viewing_key(rotxn, MAIN_ACCOUNT)?;
        let ivks = [orchard::Scope::External, orchard::Scope::Internal]
            .map(|scope| fvk.to_ivk(scope));
        Ok(ViewingKeys { fvk, ivks })
    }

    /// The address for shielded payments with the specified index, which is
    /// always the same for a seed. Nobody can tell whether two addresses belong
    /// to the same wallet.
    pub fn get_address(&self, index: u32) -> Result<orchard::Address, Error> {
        let mut rwtxn = self.env.write_txn()?;
        let address = self.put_address(&mut rwtxn, index)?;
        rwtxn.commit()?;
        Ok(address)
    }

    /// The address that follows the last one
    pub fn get_new_address(&self) -> Result<orchard::Address, Error> {
        let mut rwtxn = self.env.write_txn()?;
        let index = match self.addresses.last(&rwtxn)? {
            Some((last, _)) => {
                last.checked_add(1).ok_or(Error::TooManyAddresses)?
            }
            None => 0,
        };
        let address = self.put_address(&mut rwtxn, index)?;
        rwtxn.commit()?;
        Ok(address)
    }

    fn put_address(
        &self,
        rwtxn: &mut RwTxn,
        index: u32,
    ) -> Result<orchard::Address, Error> {
        let fvk = self.get_full_viewing_key(rwtxn, MAIN_ACCOUNT)?;
        let address =
            orchard::Address(fvk.address_at(index, orchard::Scope::External));
        self.addresses.put(rwtxn, &index, &address)?;
        Ok(address)
    }

    /// The latest address, or a new one if there is none
    pub fn get_or_generate_last_address(
        &self,
    ) -> Result<orchard::Address, Error> {
        let last = {
            let rotxn = self.env.read_txn()?;
            self.addresses.last(&rotxn)?
        };
        match last {
            Some((_, address)) => Ok(address),
            None => self.get_new_address(),
        }
    }

    /// Addresses that were given out, by index
    pub fn get_addresses(&self) -> Result<Vec<orchard::Address>, Error> {
        let rotxn = self.env.read_txn()?;
        Ok(self
            .addresses
            .iter(&rotxn)?
            .map(|(_, address)| Ok(address))
            .collect()?)
    }

    /// Address for change and mining rewards. It is never shown to anyone, so
    /// it does not need to change.
    pub fn get_internal_address(&self) -> Result<orchard::Address, Error> {
        let rotxn = self.env.read_txn()?;
        let fvk = self.get_full_viewing_key(&rotxn, MAIN_ACCOUNT)?;
        Ok(orchard::Address(
            fvk.address_at(0u32, orchard::Scope::Internal),
        ))
    }

    /// Mark accounts before `next_account` as given out, and watch those that
    /// follow
    fn watch_deposit_accounts(
        &self,
        rwtxn: &mut RwTxn,
        next_account: u32,
    ) -> Result<(), Error> {
        self.next_deposit_account.put(rwtxn, &(), &next_account)?;
        let mut account = MAIN_ACCOUNT
            + 1
            + u32::try_from(self.deposit_accounts.len(rwtxn)?)
                .map_err(|_| Error::TooManyAddresses)?;
        while account < next_account.saturating_add(DEPOSIT_LOOKAHEAD) {
            let fvk = self.get_full_viewing_key(rwtxn, account)?;
            let pk_d = DepositAddress::from_fvk(&fvk)
                .as_pk_d()
                .expect("the diversifier is zero");
            self.deposit_accounts.put(rwtxn, &pk_d, &account)?;
            account += 1;
        }
        Ok(())
    }

    /// Get a new address for deposits from scruple. Nobody can tell whether
    /// two addresses belong to the same wallet.
    pub fn get_new_deposit_address(&self) -> Result<DepositAddress, Error> {
        let mut rwtxn = self.env.write_txn()?;
        let account = self
            .next_deposit_account
            .try_get(&rwtxn, &())?
            .ok_or(Error::NoSeed)?;
        let fvk = self.get_full_viewing_key(&rwtxn, account)?;
        self.watch_deposit_accounts(&mut rwtxn, account + 1)?;
        rwtxn.commit()?;
        Ok(DepositAddress::from_fvk(&fvk))
    }

    /// Deposit addresses that were given out, oldest first
    pub fn get_deposit_addresses(&self) -> Result<Vec<DepositAddress>, Error> {
        let rotxn = self.env.read_txn()?;
        let next_account = self
            .next_deposit_account
            .try_get(&rotxn, &())?
            .unwrap_or_default();
        let mut addresses: Vec<_> = self
            .deposit_accounts
            .iter(&rotxn)?
            .filter(|(_, account)| Ok(*account < next_account))
            .map(|(pk_d, account)| {
                Ok((account, DepositAddress::from_pk_d(pk_d)))
            })
            .collect()?;
        addresses.sort_unstable();
        Ok(addresses.into_iter().map(|(_, address)| address).collect())
    }

    /// Returns `txn` after a successful load
    fn get_shard_tree<'a>(
        &self,
        txn: ShardTreeDbTxn<'a, WalletEnv>,
    ) -> Result<
        (
            ShardTree<'a, WalletEnv>,
            SharedDbTxn<'a>,
            ShardTreeDbTxn<'a, WalletEnv>,
        ),
        Error,
    > {
        let db_txn = Rc::new(RwLock::new(Some(txn)));
        let store = orchard::ShardTreeStore {
            txn: Rc::downgrade(&db_txn),
            db: self.note_commitments.clone(),
        };
        let tree = orchard::shardtree_db::load_shard_tree(store)?;
        let txn = db_txn.write().take().unwrap();
        Ok((tree, db_txn, txn))
    }

    fn get_shard_tree_rw<'a>(
        &self,
        rwtxn: RwTxn<'a>,
    ) -> Result<(ShardTree<'a, WalletEnv>, SharedDbTxn<'a>, RwTxn<'a>), Error>
    {
        let (tree, db_txn, txn) =
            self.get_shard_tree(ShardTreeDbTxn::Rw(rwtxn))?;
        match txn {
            ShardTreeDbTxn::Rw(rwtxn) => Ok((tree, db_txn, rwtxn)),
            ShardTreeDbTxn::Ro(_) => {
                unreachable!("the txn is returned as it was")
            }
        }
    }

    /// Returns the rwtxn
    fn put_shard_tree<'a>(
        rwtxn: RwTxn<'a>,
        db_txn: SharedDbTxn<'a>,
        tree: ShardTree<'a, WalletEnv>,
    ) -> Result<RwTxn<'a>, Error> {
        *db_txn.write() = Some(ShardTreeDbTxn::Rw(rwtxn));
        let store = orchard::shardtree_db::store_shard_tree(tree)?;
        drop(store);
        let txn = db_txn.write().take();
        match txn {
            Some(ShardTreeDbTxn::Rw(rwtxn)) => Ok(rwtxn),
            Some(ShardTreeDbTxn::Ro(_)) | None => {
                unreachable!("the txn was stored above")
            }
        }
    }

    /// Height and hash of the block that the wallet is synced to
    pub fn try_get_tip(&self) -> Result<Option<(u32, BlockHash)>, Error> {
        let rotxn = self.env.read_txn()?;
        Ok(self.blocks.last(&rotxn)?)
    }

    fn append_note(
        shard_tree: &mut ShardTree<'_, WalletEnv>,
        next_position: &mut u64,
        cmx: &orchard::ExtractedNoteCommitment,
        ours: bool,
    ) -> Result<(), Error> {
        let retention = if ours {
            Retention::Marked
        } else {
            Retention::Ephemeral
        };
        shard_tree
            .append(orchard::MerkleHashOrchard::from_cmx(&cmx.0), retention)?;
        *next_position += 1;
        Ok(())
    }

    /// The account that owns the note of a deposit
    fn find_deposit_account(
        &self,
        rotxn: &RoTxn,
        keys: &ViewingKeys,
        address: &DepositAddress,
        note: &orchard::Note,
    ) -> Result<Option<u32>, Error> {
        if let Some(pk_d) = address.as_pk_d()
            && let Some(account) =
                self.deposit_accounts.try_get(rotxn, &pk_d)?
        {
            return Ok(Some(account));
        }
        let is_ours = keys.fvk.scope_for_address(&note.recipient().0).is_some();
        Ok(is_ours.then_some(MAIN_ACCOUNT))
    }

    fn connect_block<'a>(
        &self,
        rwtxn: &mut RwTxn<'a>,
        shard_tree: &mut ShardTree<'a, WalletEnv>,
        keys: &ViewingKeys,
        height: u32,
        block: &WalletBlock,
    ) -> Result<(), Error> {
        let WalletBlock {
            hash: block_hash,
            prev_hash: _,
            body,
            deposits,
        } = block;
        let mut next_position = shard_tree
            .max_leaf_position(None)?
            .map_or(0, |position| u64::from(position) + 1);
        // Must be the same order as in `State::connect_block`
        for credited in deposits {
            let note = credited.note().ok_or(Error::InvalidDeposit)?;
            let address = credited.deposit.address;
            let account =
                self.find_deposit_account(rwtxn, keys, &address, &note)?;
            let position = Position::from(next_position);
            Self::append_note(
                shard_tree,
                &mut next_position,
                &note.cmx(),
                account.is_some(),
            )?;
            let Some(account) = account else {
                continue;
            };
            let fvk = self.get_full_viewing_key(rwtxn, account)?;
            self.notes.put(
                rwtxn,
                &note.nullifier(&fvk),
                &WalletNote {
                    note,
                    origin: NoteOrigin::Deposit(address),
                    height,
                    account,
                    position: orchard::PositionWrapper(position),
                },
            )?;
            if account != MAIN_ACCOUNT
                && account >= self.next_deposit_account.get(rwtxn, &())?
            {
                self.watch_deposit_accounts(rwtxn, account + 1)?;
            }
        }
        let coinbase = body
            .coinbase
            .orchard_bundle
            .iter()
            .map(|bundle| (NoteOrigin::Coinbase(*block_hash), bundle));
        let transactions = body.transactions.iter().map(|transaction| {
            (
                NoteOrigin::Transaction(transaction.txid()),
                &transaction.orchard_bundle,
            )
        });
        for (origin, bundle) in coinbase.chain(transactions) {
            for nullifier in bundle.nullifiers() {
                if let Some(note) = self.notes.try_get(rwtxn, nullifier)? {
                    self.notes.delete(rwtxn, nullifier)?;
                    self.spent_notes.put(
                        rwtxn,
                        nullifier,
                        &SpentNote {
                            note,
                            spent_height: height,
                        },
                    )?;
                }
            }
            let mut ours = HashSet::new();
            for (idx, note) in bundle.decrypt_outputs_with_keys(&keys.ivks) {
                if note.value() == Amount::ZERO {
                    continue;
                }
                ours.insert(idx);
                let position = Position::from(next_position + idx as u64);
                self.notes.put(
                    rwtxn,
                    &note.nullifier(&keys.fvk),
                    &WalletNote {
                        note,
                        origin,
                        height,
                        account: MAIN_ACCOUNT,
                        position: orchard::PositionWrapper(position),
                    },
                )?;
            }
            for (idx, cmx) in bundle.extracted_note_commitments().enumerate() {
                Self::append_note(
                    shard_tree,
                    &mut next_position,
                    cmx,
                    ours.contains(&idx),
                )?;
            }
        }
        self.blocks.put(rwtxn, &height, block_hash)?;
        Ok(())
    }

    /// Does not change the note commitment tree
    fn disconnect_block(
        &self,
        rwtxn: &mut RwTxn,
        height: u32,
    ) -> Result<(), Error> {
        let unspent: Vec<_> = self
            .spent_notes
            .iter(rwtxn)?
            .filter(|(_, spent)| Ok(spent.spent_height == height))
            .collect()?;
        for (nullifier, spent) in unspent {
            self.spent_notes.delete(rwtxn, &nullifier)?;
            self.notes.put(rwtxn, &nullifier, &spent.note)?;
        }
        let removed: Vec<_> = self
            .notes
            .iter(rwtxn)?
            .filter(|(_, note)| Ok(note.height == height))
            .map(|(nullifier, _)| Ok(nullifier))
            .collect()?;
        for nullifier in removed {
            self.notes.delete(rwtxn, &nullifier)?;
        }
        self.blocks.delete(rwtxn, &height)?;
        Ok(())
    }

    /// Replace everything that is known about the mempool
    fn update_unconfirmed(
        &self,
        rwtxn: &mut RwTxn,
        keys: &ViewingKeys,
        mempool: &[Transaction],
    ) -> Result<(), Error> {
        self.unconfirmed_notes.clear(rwtxn)?;
        self.unconfirmed_spends.clear(rwtxn)?;
        for transaction in mempool {
            let txid = transaction.txid();
            let bundle = &transaction.orchard_bundle;
            for nullifier in bundle.nullifiers() {
                if self.notes.contains_key(rwtxn, nullifier)? {
                    self.unconfirmed_spends.put(rwtxn, nullifier, &txid)?;
                }
            }
            for (_, note) in bundle.decrypt_outputs_with_keys(&keys.ivks) {
                if note.value() == Amount::ZERO {
                    continue;
                }
                self.unconfirmed_notes.put(
                    rwtxn,
                    &note.nullifier(&keys.fvk),
                    &UnconfirmedNote { note, txid },
                )?;
            }
        }
        Ok(())
    }

    /// Update the wallet to the node's tip and mempool.
    /// Does nothing if the wallet has no keys yet.
    pub fn sync<S: Source>(&self, source: &S) -> Result<(), Error> {
        let source_err = |err: S::Error| Error::Source(Box::new(err));
        if !self.has_keys()? {
            return Ok(());
        }
        let _guard = self.sync_lock.lock();
        loop {
            let fork = self.find_fork(source)?;
            let next_height = fork.map_or(0, |(height, _)| height + 1);
            let blocks = source.blocks(next_height).map_err(source_err)?;
            // Stops if the node switched to other blocks in the meantime. The
            // next sync continues from there.
            if !self.update_blocks(fork, &blocks)? {
                break;
            }
        }
        let mempool = source.mempool().map_err(source_err)?;
        let mut rwtxn = self.env.write_txn()?;
        let keys = self.get_viewing_keys(&rwtxn)?;
        self.update_unconfirmed(&mut rwtxn, &keys, &mempool)?;
        rwtxn.commit()?;
        Ok(())
    }

    /// The last block of the wallet that is still active
    fn find_fork<S: Source>(
        &self,
        source: &S,
    ) -> Result<Option<(u32, BlockHash)>, Error> {
        let mut tip = self.try_get_tip()?;
        while let Some((height, block_hash)) = tip {
            let active = source
                .block_hash(height)
                .map_err(|err| Error::Source(Box::new(err)))?;
            if active == Some(block_hash) {
                break;
            }
            tip = match height.checked_sub(1) {
                Some(height) => {
                    let rotxn = self.env.read_txn()?;
                    self.blocks
                        .try_get(&rotxn, &height)?
                        .map(|block_hash| (height, block_hash))
                }
                None => None,
            };
        }
        Ok(tip)
    }

    /// Disconnect every block after `fork`, and connect `blocks` instead.
    /// Returns whether any block was connected.
    fn update_blocks(
        &self,
        fork: Option<(u32, BlockHash)>,
        blocks: &[WalletBlock],
    ) -> Result<bool, Error> {
        let rwtxn = self.env.write_txn()?;
        let tip = self.blocks.last(&rwtxn)?;
        if tip == fork && blocks.is_empty() {
            return Ok(false);
        }
        if let Some((height, block_hash)) = fork
            && self.blocks.try_get(&rwtxn, &height)? != Some(block_hash)
        {
            // Another process synced the wallet
            return Ok(false);
        }
        let keys = self.get_viewing_keys(&rwtxn)?;
        let (mut shard_tree, mut db_txn, mut rwtxn) =
            self.get_shard_tree_rw(rwtxn)?;
        let mut prev_hash = fork.map(|(_, block_hash)| block_hash);
        let mut height = fork.map_or(0, |(height, _)| height + 1);
        if tip != fork || fork.is_none() {
            while let Some((tip_height, _)) = self.blocks.last(&rwtxn)?
                && tip_height >= height
            {
                self.disconnect_block(&mut rwtxn, tip_height)?;
            }
            let checkpoint_id =
                self.note_commitments.get_checkpoint_id(&rwtxn, prev_hash)?;
            if !shard_tree.truncate_to_checkpoint(&checkpoint_id)? {
                return Err(Error::OrchardShardTreeTruncate {
                    checkpoint: prev_hash,
                });
            }
            // Store the truncated tree before adding checkpoints, since
            // the sequence numbers of checkpoints are read from the DB
            rwtxn = Self::put_shard_tree(rwtxn, db_txn, shard_tree)?;
            (shard_tree, db_txn, rwtxn) = self.get_shard_tree_rw(rwtxn)?;
        }
        let first_seq = self.note_commitments.next_checkpoint_seq(&rwtxn)?;
        let mut is_connected = false;
        for (checkpoint_seq, block) in (first_seq..).zip(blocks) {
            if block.prev_hash != prev_hash {
                break;
            }
            self.connect_block(
                &mut rwtxn,
                &mut shard_tree,
                &keys,
                height,
                block,
            )?;
            let checkpoint_id = orchard::shardtree_db::CheckpointId {
                pos: shard_tree.max_leaf_position(None)?,
                seq: checkpoint_seq,
                tip: Some(block.hash),
            };
            let _: bool = shard_tree.checkpoint(checkpoint_id)?;
            height += 1;
            prev_hash = Some(block.hash);
            is_connected = true;
        }
        Self::put_shard_tree(rwtxn, db_txn, shard_tree)?.commit()?;
        Ok(is_connected)
    }

    /// If `replaces` is specified, then the selection includes at least one of
    /// the notes that this mempool transaction spends, so that only one of the
    /// two transactions can be mined.
    fn select_notes<R>(
        &self,
        rng: &mut R,
        value: Amount,
        replaces: Option<Txid>,
    ) -> Result<SelectedNotes, Error>
    where
        R: orchard::CryptoRng,
    {
        let rwtxn = self.env.write_txn()?;
        let mut candidates = Vec::new();
        let mut replaced = Vec::new();
        {
            let mut notes = self.notes.iter(&rwtxn)?;
            while let Some((nullifier, note)) = notes.next()? {
                match self.unconfirmed_spends.try_get(&rwtxn, &nullifier)? {
                    None => candidates.push(note),
                    Some(txid) if replaces == Some(txid) => replaced.push(note),
                    Some(_) => (),
                }
            }
        }
        if let Some(txid) = replaces
            && replaced.is_empty()
        {
            return Err(Error::NotReplaceable(txid));
        }
        rand::seq::SliceRandom::shuffle(candidates.as_mut_slice(), rng);
        let candidates = replaced.into_iter().chain(candidates);
        let mut total = Amount::ZERO;
        let mut selected = Vec::new();
        for note in candidates {
            if total >= value {
                break;
            }
            total = total
                .checked_add(note.note.value())
                .ok_or(AmountOverflowError)?;
            selected.push(note);
        }
        if total < value || selected.is_empty() {
            return Err(Error::NotEnoughFunds);
        }
        // The last block's checkpoint
        let (shard_tree, _db_txn, _rwtxn) =
            self.get_shard_tree(ShardTreeDbTxn::Rw(rwtxn))?;
        let anchor = shard_tree
            .root_at_checkpoint_depth(Some(0))?
            .ok_or(Error::NotEnoughFunds)?
            .into();
        let notes = selected
            .into_iter()
            .map(|note| {
                let path = shard_tree
                    .witness_at_checkpoint_depth(note.position.0, 0)?
                    .ok_or(Error::NotEnoughFunds)?;
                Ok((note, path.into()))
            })
            .collect::<Result<_, Error>>()?;
        Ok(SelectedNotes {
            total,
            anchor,
            notes,
        })
    }

    /// Create a transaction that makes a shielded payment, a withdrawal, or
    /// both. The remaining value returns to the wallet.
    ///
    /// Takes a while, since this creates a proof.
    pub fn create_transaction<R>(
        &self,
        mut rng: R,
        payment: Option<Payment>,
        withdrawal: Option<Withdrawal>,
        fee: Amount,
    ) -> Result<Transaction, Error>
    where
        R: orchard::CryptoRng,
    {
        self.build_transaction(
            &mut rng,
            payment,
            withdrawal,
            fee,
            Vec::new(),
            None,
        )
    }

    /// Create a transaction that makes a shielded payment, and that is valid
    /// only when its payload satisfies `program`. The remaining value returns
    /// to the wallet. The payload is not signed, so it can be set after this.
    ///
    /// See [`program`](crate::types::program) for helpers.
    /// Takes a while, since this creates a proof.
    pub fn create_transaction_with_program<R>(
        &self,
        mut rng: R,
        payment: Payment,
        fee: Amount,
        program: Vec<u8>,
    ) -> Result<Transaction, Error>
    where
        R: orchard::CryptoRng,
    {
        self.build_transaction(
            &mut rng,
            Some(payment),
            None,
            fee,
            program,
            None,
        )
    }

    /// Create a transaction that does the same as one of ours in the mempool,
    /// but pays another fee, and conflicts with it
    pub fn bump_fee<R>(
        &self,
        mut rng: R,
        original: &Transaction,
        fee: Amount,
    ) -> Result<Transaction, Error>
    where
        R: orchard::CryptoRng,
    {
        let txid = original.txid();
        let payment = {
            let rotxn = self.env.read_txn()?;
            self.payments
                .try_get(&rotxn, &txid)?
                .ok_or(Error::NotOurs(txid))?
        };
        let mut transaction = self.build_transaction(
            &mut rng,
            payment,
            original.withdrawal,
            fee,
            original.program.clone(),
            Some(txid),
        )?;
        transaction.payload = original.payload.clone();
        Ok(transaction)
    }

    /// Create a transaction that returns the notes of one of ours in the
    /// mempool to the wallet, and conflicts with it
    pub fn cancel_transaction<R>(
        &self,
        mut rng: R,
        original: Txid,
        fee: Amount,
    ) -> Result<Transaction, Error>
    where
        R: orchard::CryptoRng,
    {
        self.build_transaction(
            &mut rng,
            None,
            None,
            fee,
            Vec::new(),
            Some(original),
        )
    }

    /// Spends notes of the wallet and adds the outputs. Returns the accounts
    /// whose notes are spent.
    fn prepare_builder<R>(
        &self,
        rng: &mut R,
        payment: Option<&Payment>,
        withdrawal: Option<Withdrawal>,
        fee: Amount,
        replaces: Option<Txid>,
    ) -> Result<(orchard::Builder, Vec<u32>), Error>
    where
        R: orchard::CryptoRng,
    {
        let spent = [
            payment.map_or(Amount::ZERO, |payment| payment.value),
            withdrawal.map_or(Amount::ZERO, |withdrawal| withdrawal.payout),
            fee,
        ]
        .into_iter()
        .try_fold(Amount::ZERO, Amount::checked_add)
        .ok_or(AmountOverflowError)?;
        let SelectedNotes {
            total,
            anchor,
            notes,
        } = self.select_notes(rng, spent, replaces)?;
        let change = total.checked_sub(spent).ok_or(Error::NotEnoughFunds)?;
        let change_address = self.get_internal_address()?;
        let mut builder = orchard::Builder::new(
            orchard::BundleFlags::ENABLED,
            false,
            anchor,
        )?;
        let mut accounts = Vec::new();
        {
            let rotxn = self.env.read_txn()?;
            for (note, path) in notes {
                builder.add_spend(
                    self.get_full_viewing_key(&rotxn, note.account)?,
                    note.note,
                    path,
                )?;
                if !accounts.contains(&note.account) {
                    accounts.push(note.account);
                }
            }
        }
        if let Some(Payment { address, value }) = payment {
            builder.add_output(
                *address,
                orchard::NoteValue::from_raw(value.to_grains()),
            )?;
        }
        builder.add_output(
            change_address,
            orchard::NoteValue::from_raw(change.to_grains()),
        )?;
        Ok((builder, accounts))
    }

    fn build_transaction<R>(
        &self,
        mut rng: R,
        payment: Option<Payment>,
        withdrawal: Option<Withdrawal>,
        fee: Amount,
        program: Vec<u8>,
        replaces: Option<Txid>,
    ) -> Result<Transaction, Error>
    where
        R: orchard::CryptoRng,
    {
        let (builder, accounts) = self.prepare_builder(
            &mut rng,
            payment.as_ref(),
            withdrawal,
            fee,
            replaces,
        )?;
        let signing_keys = {
            let rotxn = self.env.read_txn()?;
            accounts
                .into_iter()
                .map(|account| {
                    self.get_spending_key(&rotxn, account)
                        .map(|key| orchard::SpendAuthorizingKey::from(&key))
                })
                .collect::<Result<Vec<_>, Error>>()?
        };
        let (orchard_bundle, _metadata) =
            builder.build(&mut rng)?.expect("the bundle has outputs");
        let transaction = Transaction {
            orchard_bundle,
            withdrawal,
            program,
            payload: Vec::new(),
        }
        .create_proof(&mut rng)?;
        let transaction =
            authorization::sign_transaction(rng, &signing_keys, transaction)?;
        let mut rwtxn = self.env.write_txn()?;
        self.payments
            .put(&mut rwtxn, &transaction.txid(), &payment)?;
        rwtxn.commit()?;
        Ok(transaction)
    }

    /// Create a transaction that spends `notes` of this wallet, which may not
    /// be mined yet, and whose spends are signed elsewhere, such as by the
    /// FROST signers of a watch-only wallet. The signatures must sign its
    /// txid. It makes a shielded payment, and is valid only when its payload
    /// satisfies `program`. The remaining value returns to the wallet.
    ///
    /// Once the notes are mined, [`Self::finish_unsigned_transaction`] creates
    /// the signed transaction.
    pub fn create_unsigned_transaction<R>(
        &self,
        mut rng: R,
        notes: Vec<orchard::Note>,
        payment: Payment,
        fee: Amount,
        program: Vec<u8>,
    ) -> Result<UnsignedTransaction, Error>
    where
        R: orchard::CryptoRng,
    {
        let total = notes
            .iter()
            .map(orchard::Note::value)
            .try_fold(Amount::ZERO, Amount::checked_add)
            .ok_or(AmountOverflowError)?;
        let change = payment
            .value
            .checked_add(fee)
            .and_then(|spent| total.checked_sub(spent))
            .ok_or(Error::NotEnoughFunds)?;
        let mut builder = orchard::Builder::new_anchor_deferred(
            orchard::BundleFlags::ENABLED,
            false,
        )?;
        {
            let rotxn = self.env.read_txn()?;
            let fvk = self.get_full_viewing_key(&rotxn, MAIN_ACCOUNT)?;
            for note in notes {
                builder.add_spend_unwitnessed(fvk.clone(), note)?;
            }
        }
        builder.add_output(
            payment.address,
            orchard::NoteValue::from_raw(payment.value.to_grains()),
        )?;
        builder.add_output(
            self.get_internal_address()?,
            orchard::NoteValue::from_raw(change.to_grains()),
        )?;
        let (orchard_bundle, _metadata) = builder.build_external(&mut rng)?;
        let transaction =
            UnsignedTransaction::new(orchard_bundle, None, program, rng)?;
        let mut rwtxn = self.env.write_txn()?;
        self.payments
            .put(&mut rwtxn, &transaction.txid(), &Some(payment))?;
        rwtxn.commit()?;
        Ok(transaction)
    }

    /// Create the signed transaction, once the notes that it spends are
    /// in a block: sets their Merkle paths, and creates the proof, which takes
    /// a while. The txid stays the same.
    pub fn finish_unsigned_transaction<R>(
        &self,
        rng: R,
        mut transaction: UnsignedTransaction,
    ) -> Result<Transaction, Error>
    where
        R: orchard::CryptoRng,
    {
        let spends = transaction.unwitnessed_spends();
        if !spends.is_empty() {
            let rwtxn = self.env.write_txn()?;
            let mut positions = Vec::new();
            for (action, nullifier) in spends {
                let note = self
                    .notes
                    .try_get(&rwtxn, &nullifier)?
                    .ok_or(Error::NotEnoughFunds)?;
                positions.push((action, note.position));
            }
            // The last block's checkpoint
            let (shard_tree, _db_txn, _rwtxn) =
                self.get_shard_tree(ShardTreeDbTxn::Rw(rwtxn))?;
            let anchor = shard_tree
                .root_at_checkpoint_depth(Some(0))?
                .ok_or(Error::NotEnoughFunds)?
                .into();
            let witnesses = positions
                .into_iter()
                .map(|(action, position)| {
                    let path = shard_tree
                        .witness_at_checkpoint_depth(position.0, 0)?
                        .ok_or(Error::NotEnoughFunds)?;
                    Ok((action, path.into()))
                })
                .collect::<Result<_, Error>>()?;
            transaction.set_witnesses(anchor, witnesses)?;
        }
        Ok(transaction.finish(rng)?)
    }

    pub fn get_balance(&self) -> Result<Balance, Error> {
        let rotxn = self.env.read_txn()?;
        let mut balance = Balance::default();
        let mut notes = self.notes.iter(&rotxn)?;
        while let Some((nullifier, note)) = notes.next()? {
            let value = note.note.value();
            balance.total = balance
                .total
                .checked_add(value)
                .ok_or(AmountOverflowError)?;
            if !self.unconfirmed_spends.contains_key(&rotxn, &nullifier)? {
                balance.available = balance
                    .available
                    .checked_add(value)
                    .ok_or(AmountOverflowError)?;
            }
        }
        Ok(balance)
    }

    /// Notes that no block has spent
    pub fn get_notes(&self) -> Result<Vec<WalletNote>, Error> {
        let rotxn = self.env.read_txn()?;
        let mut notes: Vec<_> = self
            .notes
            .iter(&rotxn)?
            .map(|(_, note)| Ok(note))
            .collect()?;
        notes.sort_by_key(|note| note.position.0);
        Ok(notes)
    }

    /// Notes that are created by transactions in the mempool
    pub fn get_unconfirmed_notes(&self) -> Result<Vec<UnconfirmedNote>, Error> {
        let rotxn = self.env.read_txn()?;
        Ok(self
            .unconfirmed_notes
            .iter(&rotxn)?
            .map(|(_, note)| Ok(note))
            .collect()?)
    }
}

impl Watchable<()> for Wallet {
    type WatchStream = std::pin::Pin<Box<dyn Stream<Item = ()> + Send>>;

    /// Get a signal that notifies whenever the wallet changes
    fn watch(&self) -> Self::WatchStream {
        let watchables = [
            self.seed.watch().clone(),
            self.full_viewing_key.watch().clone(),
            self.addresses.watch().clone(),
            self.blocks.watch().clone(),
            self.next_deposit_account.watch().clone(),
            self.notes.watch().clone(),
            self.unconfirmed_notes.watch().clone(),
            self.unconfirmed_spends.watch().clone(),
        ];
        let streams = StreamMap::from_iter(
            watchables.into_iter().map(WatchStream::new).enumerate(),
        );
        let streams_len = streams.len();
        Box::pin(streams.ready_chunks(streams_len).map(|signals| {
            assert_ne!(signals.len(), 0);
            #[allow(clippy::unused_unit)]
            ()
        }))
    }
}
