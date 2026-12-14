//! The `grindstone` binary on top of the grindstone library: transcript
//! discovery under a Claude projects root or a Codex home ([`scan`]),
//! incremental Parquet datasets with a manifest ([`manifest`],
//! [`parquet_io`]) and integrity checks ([`check`]).
//!
//! The library derives rows and record batches from bytes it is handed and
//! carries none of this crate's dependencies (clap, rayon, Parquet writing,
//! local time zones). The modules are public for the binary's own tests;
//! their API is not held stable across versions, the binary's command line
//! and the dataset it writes are.

pub mod check;
pub mod export;
pub mod manifest;
pub mod parquet_io;
pub mod scan;
pub mod util;
