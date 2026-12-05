//! Benchmarks for Alpen database implementations.
//!
//! This crate contains benchmarks for various implementations.

// Bench-only dependencies are listed under `[dependencies]` so `required-features`
// can gate them; bind them here so the library target satisfies `unused_crate_dependencies`.
use arbitrary as _;
use criterion as _;
#[cfg(feature = "db")]
use strata_asm_manifest_types as _;
#[cfg(feature = "db")]
use strata_db_types as _;
#[cfg(feature = "db")]
use tempfile as _;

#[cfg(feature = "db")]
pub mod db;
