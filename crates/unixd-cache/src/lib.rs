//! Bounded on-disk response and binary blob cache.
//!
//! Each entry has two horizons: while fresh it is served without asking
//! upstream, and after that, until its stale horizon, it may answer only when
//! upstream fails with a [`Failure`] that [serves
//! stale](Failure::serves_stale). One file lock per key, held across processes,
//! makes concurrent callers fetch a key once. Writes use barrier-ordered atomic
//! renames, and a write that crosses a hard cap prunes the cache to its
//! targets.
//!
//! The crate is synchronous and needs no async runtime, so a daemon and a
//! direct in-process call share the same cache.
//!
//! ## Quick start
//!
//! ```
//! use std::time::Duration;
//!
//! use unixd_cache::{Cache, Key, Limits, Lookup, Policy};
//!
//! let root = tempfile::tempdir()?;
//! let cache = Cache::open(root.path().join("cache"), 1, Limits::default())?;
//! let key = Key::builder("search").part("query", "rust")?.build();
//!
//! let lock = cache.lock(&key)?;
//! if let Lookup::Miss = lock.lookup::<String>()? {
//!     let fetched = String::from("result");
//!     lock.store(
//!         &fetched,
//!         Policy::new(Duration::from_mins(1), Duration::from_hours(1)),
//!     )?;
//! }
//!
//! assert!(matches!(cache.lookup::<String>(&key)?, Lookup::Fresh(_)));
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ## Cargo features
// Inner attribute cannot follow a `use` import.
// ast-grep-ignore: no-stuttering-call
#![doc = document_features::document_features!()]
#![cfg_attr(docsrs, feature(doc_cfg))]

mod assets;
mod blob;
mod entry;
mod error;
mod key;
mod limits;
mod policy;
mod prune;
mod store;

pub use blob::{
    Blob, BlobOptions, BlobReader,
    codec::{Compression, Encoding},
};
pub use entry::{Cached, Lookup, Stored, Validated, Validator};
pub use error::Error;
pub use key::{Key, KeyBuilder};
pub use limits::{Limits, Maintenance, Prune, Usage};
pub use policy::{Failure, Policy, Source};
pub use store::{Cache, KeyLock};
#[doc(no_inline)]
pub use unixd_os::clock::{Clock, ManualClock, SystemClock};
#[doc(no_inline)]
pub use unixd_os::runtime::default_cache_root as default_root;
