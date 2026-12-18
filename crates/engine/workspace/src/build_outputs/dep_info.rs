//! Reads just enough of rustc's Makefile-style dep-info to recover source provenance.
//!
//! The first complete rule lists every input used by one rustc unit. Build-output discovery needs
//! that dependency side: an exact package target root identifies the owner, and paths below a Cargo
//! build-script output directory identify generated Rust files. `depinfo` supplies the rustc/Cargo
//! format knowledge; this module only owns rust-glancer's input bound and non-empty-file policy.

use std::{
    fs::File,
    path::{Path, PathBuf},
};

use depinfo::RustcDepInfo;
use rg_std::io::read_to_string_limited;

const MAX_DEP_INFO_BYTES: u64 = 8 * 1024 * 1024;

/// Reads the dependency/source side of the first complete Makefile rule emitted by rustc.
pub(super) fn rustc_input_paths(path: &Path) -> Option<Vec<PathBuf>> {
    let file = File::open(path).ok()?;
    if file.metadata().ok()?.len() > MAX_DEP_INFO_BYTES {
        return None;
    }

    let contents = read_to_string_limited(file, MAX_DEP_INFO_BYTES).ok()?;
    let paths = RustcDepInfo::new(&contents).ok()?.files;
    (!paths.is_empty()).then_some(paths)
}
