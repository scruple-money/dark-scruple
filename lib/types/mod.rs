//! Mostly a wrapper around [`dark_scruple_types`]
use std::sync::LazyLock;

pub use dark_scruple_types::*;

// Do not make this public outside of this crate, as it could break semver
pub(crate) static VERSION: LazyLock<Version> = LazyLock::new(|| {
    const VERSION_STR: &str = env!("CARGO_PKG_VERSION");
    semver::Version::parse(VERSION_STR).unwrap().into()
});
