//! The server follows Rust and Cargo files on its own. An engine tells the server
//! about other files when analysis first looks for them.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
    time::SystemTime,
};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservedFile {
    pub path: PathBuf,
    /// Captured before the lookup. The server can detect changes that happened while the
    /// notification was in flight, including creation of a previously missing file.
    pub identity: Option<FileIdentity>,
}

impl ObservedFile {
    pub fn capture(path: &Path) -> Self {
        Self {
            path: path.to_owned(),
            identity: FileIdentity::read(path),
        }
    }
}

/// The server already follows these paths for module and Cargo target discovery, even
/// before any engine has observed them.
pub fn is_rust_or_cargo_file(path: &Path) -> bool {
    path.extension() == Some(OsStr::new("rs"))
        || matches!(
            path.file_name().and_then(OsStr::to_str),
            Some("Cargo.toml" | "Cargo.lock")
        )
}

/// Cheap disk identity for suppressing repeated events. Exact content checks belong to analysis.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileIdentity {
    len: u64,
    modified: SystemTime,
}

impl FileIdentity {
    pub fn read(path: &Path) -> Option<Self> {
        let metadata = path.metadata().ok()?;
        if !metadata.is_file() {
            return None;
        }
        Some(Self {
            len: metadata.len(),
            modified: metadata.modified().ok()?,
        })
    }
}
