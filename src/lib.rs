//! forge-db: an embedded, ordered key-value store built on a log-structured merge tree.
//!
//! Writes go to a write-ahead log and an in-memory table. Full memtables are
//! written out as immutable sorted tables, and compaction merges those tables
//! down through levels. See [`Db`] for the API and the README for the design.
//!
//! The crate has no dependencies. All storage goes through the [`fs::Fs`] trait,
//! which has a real implementation and a simulated one that can lose power at
//! any storage operation. [`torture`] drives the engine against that simulator.
//!
//! ```
//! use forgedb::{Db, Options};
//! use forgedb::fs::SimFs;
//! use std::sync::Arc;
//!
//! let mut db = Db::open(Arc::new(SimFs::new(1)), Options::default())?;
//! db.put("fruit/apple", "red")?;
//! db.put("fruit/banana", "yellow")?;
//! db.delete("fruit/apple")?;
//! assert_eq!(db.get("fruit/banana")?, Some(b"yellow".to_vec()));
//! assert_eq!(db.get("fruit/apple")?, None);
//! # Ok::<(), forgedb::Error>(())
//! ```

pub mod bloom;
pub mod db;
pub mod fs;
pub mod manifest;
pub mod merge;
pub mod sstable;
pub mod torture;
pub mod util;
pub mod wal;

pub use db::{Batch, Db, LevelStats, Options, Recovery, Scan, Stats};

/// One write: a key and its new value, or `None` to delete the key.
pub type Op = (Vec<u8>, Option<Vec<u8>>);

#[derive(Debug)]
pub enum Error {
    /// The storage layer failed.
    Io(std::io::Error),
    /// A file on disk is not what the engine wrote: a checksum or a structure check failed.
    Corruption(String),
    /// The caller passed something the store cannot hold.
    InvalidArgument(String),
    /// An earlier write failed part way through. The handle is read-only; reopen the database.
    Failed,
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Error {
        Error::Io(err)
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(err) => write!(f, "storage error: {err}"),
            Error::Corruption(what) => write!(f, "corruption: {what}"),
            Error::InvalidArgument(what) => write!(f, "invalid argument: {what}"),
            Error::Failed => write!(f, "an earlier write failed; reopen the database"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(err) => Some(err),
            _ => None,
        }
    }
}
