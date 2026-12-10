//! Finding the expanders that apply to a Cargo workspace.
//!
//! A bundle describes macros exported by one Cargo package and the versions it
//! supports. A registry index groups these bundles by package name.
//! [`ProcExpanderRegistry::select`] uses the resolved [`ProcMacroPackage`] to
//! choose a rule for each supported export.

use std::{
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use rg_macro_expand::expander_limits::MAX_BYTES;
use toml_edit::Document;

use self::{
    files::Files,
    manifest::{check_keys, string_list},
    selection::DisabledExport,
    snapshot::Snapshot,
};
pub use self::{requirements::ProcMacroPackage, selection::SelectedExpander};

mod bundle;
mod expander_tests;
mod files;
mod manifest;
mod requirements;
mod selection;
mod snapshot;
#[cfg(test)]
mod tests;

const CONFIG_PATH: &str = ".rust-glancer/proc-macros.toml";

/// The expander sources and overrides available to one workspace.
///
/// Lookup starts with individual bundles supplied by the workspace, then visits
/// its configured registries in order. The registry shipped with Rust Glancer
/// supplies the remaining exports. A workspace can disable an export across all sources.
pub struct ProcExpanderRegistry {
    workspace: PathBuf,
    bundles: Vec<Files>,
    registries: Vec<Snapshot>,
    disables: Vec<DisabledExport>,
}

impl ProcExpanderRegistry {
    /// Open the registry indexes once during workspace loading. A workspace with no
    /// `.rust-glancer/proc-macros.toml` uses the shipped registry on its own.
    /// [`Self::select`] reads the relevant bundle manifests when a package is known.
    pub fn load(workspace: &Path) -> Result<Self> {
        let config = WorkspaceConfig::load(&workspace.join(CONFIG_PATH))?;
        let bundles = config
            .bundles
            .into_iter()
            .map(|path| Files::Directory(workspace.join(path)))
            .collect();
        let mut registries = Vec::new();
        for path in config.registries {
            let location = workspace.join(&path);
            let snapshot = Files::open(&location)
                .and_then(|files| Snapshot::open(&path, files))
                .with_context(|| format!("open proc-macro registry {}", location.display()))?;
            registries.push(snapshot);
        }
        registries.push(Snapshot::open("central", Files::Embedded)?);
        Ok(Self {
            workspace: workspace.to_owned(),
            bundles,
            registries,
            disables: config.disables,
        })
    }

    /// Compile the requested bundles and their peers for the same Cargo packages,
    /// then run test cases for the requested paths. An empty list checks every bundle.
    pub fn check(root: &Path, bundles: &[String]) -> Result<usize> {
        anyhow::ensure!(root.is_dir(), "expected a registry checkout directory");
        let snapshot = Snapshot::open("registry", Files::open(root)?)?;
        expander_tests::run(root, &snapshot, bundles)
    }

    /// Compile and validate every bundle, write the snapshot, and return its SHA-256.
    pub fn pack(directory: &Path, destination: &Path) -> Result<String> {
        let snapshot = Snapshot::open("registry", Files::open(directory)?)?;
        Files::write_archive(destination, &snapshot.packed_files()?)
    }
}

/// The user's paths and export overrides, before paths are resolved or registries opened.
#[derive(Default)]
struct WorkspaceConfig {
    bundles: Vec<String>,
    registries: Vec<String>,
    disables: Vec<DisabledExport>,
}

impl WorkspaceConfig {
    fn load(path: &Path) -> Result<Self> {
        let config = match fs::metadata(path) {
            Ok(meta) => {
                anyhow::ensure!(meta.is_file(), "expected a regular registry config");
                Files::read(fs::File::open(path)?, MAX_BYTES)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e.into()),
        };
        let doc = Document::parse(config).context("parse proc-macro workspace config")?;
        let table = doc.as_table();
        check_keys(table, &["bundles", "registries", "disable"])?;
        let mut config = Self {
            bundles: string_list(table.get("bundles"), "bundles")?,
            registries: string_list(table.get("registries"), "registries")?,
            ..Self::default()
        };
        if let Some(entries) = table.get("disable") {
            for entry in entries
                .as_array_of_tables()
                .context("expected [[disable]]")?
            {
                config.disables.push(DisabledExport::parse(entry)?);
            }
        }
        Ok(config)
    }
}
