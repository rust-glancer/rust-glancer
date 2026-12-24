//! Cargo workspace discovery shared by editor routing and metadata loading.

use std::{
    env,
    ffi::OsStr,
    fmt, io,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

pub fn cargo_program() -> PathBuf {
    env::var("CARGO").map_or_else(|_| PathBuf::from("cargo"), PathBuf::from)
}

/// Opening a project can request rust-src explicitly, but should never fetch a whole
/// toolchain just because a rust-toolchain.toml mentions it.
pub const NO_RUSTUP_AUTO_INSTALL_ENV: (&str, &str) = ("RUSTUP_AUTO_INSTALL", "0");

/// Run workspace discovery tools where rustup can see the project's toolchain override.
pub fn toolchain_command(program: impl AsRef<OsStr>, cwd: &Path) -> Command {
    let mut command = Command::new(program);
    command.current_dir(cwd).envs([NO_RUSTUP_AUTO_INSTALL_ENV]);
    command
}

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

pub fn locate_workspace_manifest(
    cargo: &OsStr,
    cwd: &Path,
    manifest_path: &Path,
) -> Result<PathBuf, LocateProjectError> {
    let output = toolchain_command(cargo, cwd)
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
