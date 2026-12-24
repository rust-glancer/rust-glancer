//! The Cargo packages, targets and settings used to interpret a workspace's Rust code.
//!
//! Loading [`WorkspaceMetadata`] also selects proc-macro rules using the package
//! versions and features Cargo resolved. Analysis queries can then read the settings
//! or rule they need for one package.

use std::{error::Error, fmt, io, path::PathBuf};

pub use self::{
    build_outputs::{CargoBuildOutputScanStats, CargoGeneratedSources},
    cargo::{CargoMetadataConfig, CargoMetadataTarget, LoadedCargoMetadata},
    config::CrateConfig,
    inputs::{ExpanderDefinitionInput, PackageInput, TargetInput, WorkspaceInput},
    lower::WorkspaceLoweringConfig,
    model::{
        CargoTarget, Package, PackageDependency, PackageId, PackageOrigin, TargetKind,
        WorkspaceMetadata,
    },
    rustc::RustcTarget,
    sysroot::{SysrootCrate, SysrootError, SysrootSources},
    workspace_config::{ProcMacroConfig, ProcMacroDisable},
};

mod build_outputs;
mod cargo;
mod cargo_lockfile;
mod config;
mod inputs;
mod lower;
mod model;
mod path;
mod rustc;
mod sysroot;
#[doc(hidden)]
pub mod testonly;
#[cfg(test)]
mod tests;
mod workspace_config;

pub type WorkspaceMetadataResult<T> = Result<T, WorkspaceMetadataError>;

#[derive(Debug)]
pub enum WorkspaceMetadataError {
    CargoMetadata(cargo_metadata::Error),
    Path(io::Error),
    ExpanderRegistry(Box<dyn Error + Send + Sync>),
    Config {
        path: PathBuf,
        error: Box<dyn Error + Send + Sync>,
    },
    RustcHostTarget {
        error: io::Error,
    },
    RustcHostTargetCommandFailed {
        status: String,
        stderr: String,
    },
    RustcHostTargetMissing {
        stdout: String,
    },
    RustcTargetCfg {
        target: String,
        error: io::Error,
    },
    RustcTargetCfgCommandFailed {
        target: String,
        status: String,
        stderr: String,
    },
}

impl fmt::Display for WorkspaceMetadataError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CargoMetadata(error) => {
                write!(f, "while attempting to load Cargo metadata: {error}")
            }
            Self::Path(error) => write!(f, "{error}"),
            Self::ExpanderRegistry(error) => write!(f, "proc-macro registry: {error}"),
            Self::Config { path, .. } => write!(f, "load workspace config {}", path.display()),
            Self::RustcHostTarget { error } => {
                write!(f, "while attempting to detect rustc host target: {error}")
            }
            Self::RustcHostTargetCommandFailed { status, stderr } => {
                write!(
                    f,
                    "rustc -vV failed while detecting host target: status {status}, stderr: {stderr}"
                )
            }
            Self::RustcHostTargetMissing { stdout } => write!(
                f,
                "rustc -vV output did not contain a host target line: {stdout:?}"
            ),
            Self::RustcTargetCfg { target, error } => {
                write!(
                    f,
                    "while attempting to detect cfg options for {target}: {error}"
                )
            }
            Self::RustcTargetCfgCommandFailed {
                target,
                status,
                stderr,
            } => {
                write!(
                    f,
                    "rustc --print cfg failed for {target}: status {status}, stderr: {stderr}"
                )
            }
        }
    }
}

impl Error for WorkspaceMetadataError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CargoMetadata(error) => Some(error),
            Self::Path(error) => Some(error),
            Self::ExpanderRegistry(error) | Self::Config { error, .. } => Some(error.as_ref()),
            Self::RustcHostTarget { error } => Some(error),
            Self::RustcTargetCfg { error, .. } => Some(error),
            Self::RustcHostTargetCommandFailed { .. }
            | Self::RustcHostTargetMissing { .. }
            | Self::RustcTargetCfgCommandFailed { .. } => None,
        }
    }
}
