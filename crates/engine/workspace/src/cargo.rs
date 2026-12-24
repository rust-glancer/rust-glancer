use std::{
    collections::HashSet,
    env,
    path::{Path, PathBuf},
};

use rg_cfg_eval::CfgOptions;
use rg_std::{
    MemorySize,
    cargo::{NO_RUSTUP_AUTO_INSTALL_ENV, cargo_program},
};
use serde::{Deserialize, Serialize};

use crate::{
    RustcTarget, WorkspaceMetadataError, WorkspaceMetadataResult,
    cargo_lockfile::CargoMetadataLockfile, path::canonicalize_path,
};

pub(crate) fn cargo_home(current_dir: &Path) -> Option<PathBuf> {
    env::var_os("CARGO_HOME")
        .filter(|path| !path.is_empty())
        .map(|path| current_dir.join(path))
        .or_else(|| env::home_dir().map(|home| home.join(".cargo")))
}

/// Options used when asking Cargo for the workspace graph.
///
/// Cargo metadata includes dependencies for every platform unless callers pass
/// `--filter-platform`. Analysis wants one concrete graph, so the default resolves the current
/// rustc host triple and lets Cargo prune target-specific dependencies before lowering starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, MemorySize)]
pub struct CargoMetadataConfig {
    target: CargoMetadataTarget,
    all_features: bool,
    no_default_features: bool,
    features: Vec<String>,
}

impl CargoMetadataConfig {
    /// Uses an explicit target triple instead of auto-detecting the rustc host target.
    pub fn target_triple(mut self, target_triple: impl Into<String>) -> Self {
        self.target = RustcTarget::new(target_triple)
            .map(CargoMetadataTarget::Triple)
            .unwrap_or(CargoMetadataTarget::Auto);
        self
    }

    /// Enables or disables Cargo's all-features metadata resolution mode.
    pub fn all_features(mut self, enabled: bool) -> Self {
        self.all_features = enabled;
        self
    }

    /// Enables or disables Cargo's no-default-features metadata resolution mode.
    pub fn no_default_features(mut self, enabled: bool) -> Self {
        self.no_default_features = enabled;
        self
    }

    /// Sets the explicit Cargo feature names to pass to Cargo metadata.
    pub fn custom_features(
        mut self,
        features: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.features = features
            .into_iter()
            .map(Into::into)
            .map(|feature| feature.trim().to_string())
            .filter(|feature| !feature.is_empty())
            .collect();
        self
    }

    /// Returns the configured target selection before auto-detection is resolved.
    pub fn target(&self) -> &CargoMetadataTarget {
        &self.target
    }

    /// Returns whether Cargo should enable every feature during metadata resolution.
    pub fn all_features_enabled(&self) -> bool {
        self.all_features
    }

    /// Returns whether Cargo should disable default features during metadata resolution.
    pub fn no_default_features_enabled(&self) -> bool {
        self.no_default_features
    }

    /// Returns the explicit Cargo feature names to enable during metadata resolution.
    pub fn features(&self) -> &[String] {
        &self.features
    }

    /// Loads metadata for the given directory's `Cargo.toml` and probes its target cfg.
    /// Pass a workspace root when Cargo has already located it for this load.
    pub fn load_metadata_with_target_cfg(
        &self,
        manifest_dir: impl AsRef<Path>,
        workspace_root: Option<&Path>,
    ) -> WorkspaceMetadataResult<LoadedCargoMetadata> {
        let manifest_dir = manifest_dir.as_ref();
        let target = self.resolved_target(manifest_dir)?;
        let target_cfg = target.cfg_options(manifest_dir)?;
        let mut command = self.metadata_command_for_target(manifest_dir, &target);
        self.apply_configured_features(&mut command);
        let lockfile = CargoMetadataLockfile::prepare(&mut command, manifest_dir, workspace_root);
        let metadata = command
            .exec()
            .map_err(WorkspaceMetadataError::CargoMetadata)?;

        Ok(LoadedCargoMetadata {
            metadata,
            target_cfg,
            configured_lockfile: lockfile.configured_path,
        })
    }

    /// Runs `cargo metadata --no-deps` and returns canonical workspace member manifests.
    ///
    /// This gives update code a cheap Cargo-backed discovery probe for new workspace members
    /// without constructing a partial analysis graph or resolving third-party dependencies.
    pub fn load_workspace_member_manifest_paths(
        &self,
        manifest_dir: impl AsRef<Path>,
    ) -> WorkspaceMetadataResult<Vec<PathBuf>> {
        let manifest_dir = manifest_dir.as_ref();
        let target = self.resolved_target(manifest_dir)?;
        let metadata = self
            .metadata_command_for_target(manifest_dir, &target)
            .no_deps()
            .exec()
            .map_err(WorkspaceMetadataError::CargoMetadata)?;
        let workspace_members = metadata
            .workspace_members
            .iter()
            .map(ToString::to_string)
            .collect::<HashSet<_>>();

        metadata
            .packages
            .into_iter()
            .filter(|package| workspace_members.contains(&package.id.to_string()))
            .map(|package| {
                canonicalize_path(package.manifest_path.as_std_path())
                    .map_err(WorkspaceMetadataError::Path)
            })
            .collect()
    }

    fn metadata_command_for_target(
        &self,
        manifest_dir: &Path,
        target: &RustcTarget,
    ) -> cargo_metadata::MetadataCommand {
        let mut command = cargo_metadata::MetadataCommand::new();
        // Use the same starting directory for path dependencies and Cargo config as cargo check.
        // On Windows, an absolute canonicalized manifest can carry a verbatim path prefix
        // that Rust strips from the child process's working directory.
        command
            .cargo_path(cargo_program())
            .current_dir(manifest_dir)
            .env(NO_RUSTUP_AUTO_INSTALL_ENV.0, NO_RUSTUP_AUTO_INSTALL_ENV.1)
            .manifest_path("Cargo.toml")
            .other_options(vec![
                "--filter-platform".to_string(),
                target.as_str().to_string(),
            ]);
        command
    }

    fn apply_configured_features(&self, command: &mut cargo_metadata::MetadataCommand) {
        if !self.features.is_empty() {
            command.features(cargo_metadata::CargoOpt::SomeFeatures(
                self.features.clone(),
            ));
        }
        if self.all_features {
            command.features(cargo_metadata::CargoOpt::AllFeatures);
        }
        if self.no_default_features {
            command.features(cargo_metadata::CargoOpt::NoDefaultFeatures);
        }
    }

    fn resolved_target(&self, manifest_dir: &Path) -> WorkspaceMetadataResult<RustcTarget> {
        match &self.target {
            CargoMetadataTarget::Auto => RustcTarget::detect_host(manifest_dir),
            CargoMetadataTarget::Triple(target) => Ok(target.clone()),
        }
    }
}

impl Default for CargoMetadataConfig {
    fn default() -> Self {
        Self {
            target: CargoMetadataTarget::Auto,
            all_features: false,
            no_default_features: false,
            features: Vec::new(),
        }
    }
}

/// Target platform selection for Cargo metadata filtering.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, MemorySize)]
pub enum CargoMetadataTarget {
    /// Detect the host triple from `rustc -vV`.
    Auto,
    /// Pass this target triple to `cargo metadata --filter-platform`.
    Triple(RustcTarget),
}

/// Raw Cargo metadata plus the resolved target cfg facts it should be lowered with.
#[derive(Debug)]
pub struct LoadedCargoMetadata {
    pub metadata: cargo_metadata::Metadata,
    pub target_cfg: CfgOptions,
    /// The project lockfile selected through Cargo config or environment variables.
    pub configured_lockfile: Option<PathBuf>,
}
