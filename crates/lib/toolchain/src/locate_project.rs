use std::{
    fmt, io,
    path::{Path, PathBuf},
    process::ExitStatus,
};

use crate::RustTool;

/// Keep unsuccessful Cargo exits separate from failures to run Cargo or read its answer.
#[derive(Debug)]
pub enum LocateProjectError {
    Io(io::Error),
    CommandFailed { status: ExitStatus, stderr: String },
}

impl fmt::Display for LocateProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::CommandFailed { status, stderr } => {
                write!(f, "cargo locate-project exited with {status}: {stderr}")
            }
        }
    }
}

impl std::error::Error for LocateProjectError {}

/// Pass the manifest relative to Cargo's working directory. On Windows, the working
/// directory can lose its `\\?\` prefix while an absolute manifest argument keeps it.
pub fn locate_workspace_manifest(
    cwd: &Path,
    manifest_path: &Path,
) -> Result<PathBuf, LocateProjectError> {
    let output = RustTool::Cargo
        .command(cwd)
        .args([
            "locate-project",
            "--workspace",
            "--message-format=plain",
            "--manifest-path",
        ])
        .arg(manifest_path)
        .output()
        .map_err(LocateProjectError::Io)?;
    if !output.status.success() {
        return Err(LocateProjectError::CommandFailed {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }

    let stdout = String::from_utf8(output.stdout)
        .map_err(|error| LocateProjectError::Io(io::Error::other(error)))?;
    let manifest = stdout.trim_end_matches(['\r', '\n']);
    if manifest.is_empty() {
        return Err(LocateProjectError::Io(io::Error::other(
            "cargo locate-project returned an empty workspace manifest path",
        )));
    }
    Ok(PathBuf::from(manifest))
}
