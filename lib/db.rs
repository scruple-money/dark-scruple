//! Database errors

use thiserror::Error as ThisError;

/// Any error of the database layer
#[derive(Debug, ThisError)]
#[error(transparent)]
#[repr(transparent)]
pub struct Error(Box<sneed::Error>);

/// Implement `From` for every error that a database operation can return.
/// The type must implement `From<crate::db::Error>`.
macro_rules! impl_from_db_errors {
    ($ty:ty) => {
        $crate::db::impl_from_db_errors!(
            @impl $ty;
            Db: sneed::db::Error,
            Db: sneed::db::error::Clear,
            Db: sneed::db::error::Delete,
            Db: sneed::db::error::First,
            Db: sneed::db::error::Get,
            Db: sneed::db::error::IterInit,
            Db: sneed::db::error::IterItem,
            Db: sneed::db::error::Last,
            Db: sneed::db::error::Len,
            Db: sneed::db::error::Put,
            Db: sneed::db::error::RangeInit,
            Db: sneed::db::error::TryGet,
            Env: sneed::env::Error,
            Env: sneed::env::error::CreateDb,
            Env: sneed::env::error::OpenDb,
            Env: sneed::env::error::OpenEnv,
            Env: sneed::env::error::ReadTxn,
            Env: sneed::env::error::WriteTxn,
            Read: sneed::rotxn::Error,
            Read: sneed::rotxn::error::Commit,
            Write: sneed::rwtxn::Error,
            Write: sneed::rwtxn::error::Commit,
        );
    };
    (@impl $ty:ty; $($variant:ident: $err:ty,)*) => {
        $(
            impl From<$err> for $ty {
                fn from(err: $err) -> Self {
                    let err = sneed::Error::$variant(err.into());
                    <Self as From<$crate::db::Error>>::from(
                        $crate::db::Error::new(err)
                    )
                }
            }
        )*
    };
}
pub(crate) use impl_from_db_errors;

impl Error {
    pub(crate) fn new(err: sneed::Error) -> Self {
        Self(Box::new(err))
    }
}

impl_from_db_errors!(Error);

/// A database was created by a version that is not compatible with this one
#[derive(Debug, ThisError)]
#[error(
    "Incompatible DB version ({version}). \
     Please clear the DB (`{}`) and re-sync",
    .db_path.display()
)]
pub struct IncompatibleVersion {
    pub version: crate::types::Version,
    pub db_path: std::path::PathBuf,
}

/// The oldest version whose databases can be used.
/// 0.27.0 has shorter headers, and only keeps some note commitment trees.
pub const MIN_DB_VERSION: crate::types::Version = crate::types::Version {
    major: 0,
    minor: 27,
    patch: 0,
};

/// Oldest version whose wallet DB can still be used. The wallet notices that
/// the blockchain was replaced, and syncs again.
pub const MIN_WALLET_DB_VERSION: crate::types::Version =
    crate::types::Version {
        major: 0,
        minor: 20,
        patch: 0,
    };
