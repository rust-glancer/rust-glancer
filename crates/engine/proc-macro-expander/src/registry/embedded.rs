//! The bundled registry's index and independently compressed release bundles.
//!
//! `build.rs` verifies the pinned `central/registry.rgpack` and writes the three
//! files below to Cargo's `OUT_DIR`. These includes put them in the binary so a
//! workspace can look up its packages and open only the bundles it needs.

use std::{collections::BTreeMap, ops::Range};

use anyhow::{Context as _, Result};
use miniz_oxide::inflate::decompress_to_vec_with_limit;

/// The plain TOML index from the snapshot. It maps Cargo package names to their
/// release bundle directories and can be read before decompressing any bundles.
pub(super) const INDEX: &str = include_str!(concat!(env!("OUT_DIR"), "/registry-index.toml"));

/// One entry per release bundle, sorted by directory for binary search. An entry
/// gives the range to read from `DATA` and the size limit for decompression.
const BUNDLES: &[EmbeddedBundle] = include!(concat!(env!("OUT_DIR"), "/registry-bundles.rs"));

/// The bundle chunks, stored back to back. Each chunk contains a DEFLATE-compressed
/// JSON map from bundle-relative names such as `bundle.toml` to their file contents.
const DATA: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/registry-bundles.bin"));

pub(super) struct EmbeddedBundle {
    directory: &'static str,
    bytes: Range<usize>,
    decoded_bytes: usize,
}

impl EmbeddedBundle {
    /// Open just the files in this release bundle. The caller keeps them together
    /// while selecting rules and drops the map once it has read what it needs.
    pub(super) fn open(directory: &str) -> Result<BTreeMap<String, String>> {
        let position = BUNDLES
            .binary_search_by_key(&directory, |bundle| bundle.directory)
            .ok()
            .with_context(|| format!("missing embedded bundle {directory}"))?;
        let bundle = &BUNDLES[position];
        let compressed = &DATA[bundle.bytes.clone()];
        let decoded = decompress_to_vec_with_limit(compressed, bundle.decoded_bytes)
            .context("decompress embedded bundle")?;
        serde_json::from_slice(&decoded).context("read decompressed bundle files")
    }
}
