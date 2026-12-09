use std::path::{Path, PathBuf};

use rg_cfg_eval::CfgOptions;
use rg_proc_macro_expander::registry::SelectedExpander;
use rg_std::MemorySize;
use rg_text::RustEdition;
use wincode::{SchemaRead, SchemaWrite};

use super::{
    dependency::PackageDependency,
    target::{CargoTarget, TargetKind},
};
use crate::{CargoGeneratedSources, SysrootCrate};

/// Stable package identifier inside a normalized workspace metadata snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Hash, derive_more::Display, MemorySize)]
#[display("{_0}")]
pub struct PackageId(#[memsize(inline)] pub(crate) String);

impl PackageId {
    pub(crate) fn sysroot(krate: SysrootCrate) -> Self {
        Self(format!("sysroot:{}", krate.name()))
    }
}

/// Where one normalized package came from.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize, SchemaRead, SchemaWrite)]
pub enum PackageOrigin {
    Workspace,
    OtherDependency,
    Sysroot(SysrootCrate),
    RegistryDependency,
}

impl PackageOrigin {
    pub fn is_sysroot(&self) -> bool {
        matches!(self, Self::Sysroot(_))
    }
}

/// Normalized package metadata relevant to later analysis phases.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize)]
pub struct Package {
    pub id: PackageId,
    pub name: String,
    pub edition: RustEdition,
    pub origin: PackageOrigin,
    pub is_workspace_member: bool,
    pub manifest_path: PathBuf,
    pub cfg_options: CfgOptions,
    /// Every feature declared in this package's manifest, including inactive features.
    pub declared_features: Vec<String>,
    /// Rules selected for this package's actual source and version at metadata load.
    pub proc_macro_expanders: Vec<SelectedExpander>,
    /// Generated sources recovered from one existing Cargo compilation.
    ///
    /// This remains separate from ordinary package metadata because it is an approximate snapshot
    /// of user-produced build outputs. Source queries use it so `include!` path resolution can
    /// use the captured compile-time environment without consulting or executing Cargo.
    pub cargo_generated_sources: Option<CargoGeneratedSources>,
    pub targets: Vec<CargoTarget>,
    pub dependencies: Vec<PackageDependency>,
}

impl Package {
    /// The filtered order defines crate slots in workspace inputs and semantic queries.
    pub fn analyzed_targets(&self) -> impl Iterator<Item = &CargoTarget> {
        self.targets.iter().filter(|target| {
            self.is_workspace_member
                || matches!(target.kind, TargetKind::Lib | TargetKind::ProcMacro)
        })
    }

    /// Returns the package root directory, modeled as the parent of `Cargo.toml`.
    pub fn root_dir(&self) -> &Path {
        self.manifest_path
            .parent()
            .expect("package manifest path should have a parent directory")
    }
}
