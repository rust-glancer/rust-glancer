//! Finding the expanders that apply to a Cargo workspace.
//!
//! A bundle describes macros exported by one Cargo package and the versions it
//! supports. A registry index groups these bundles by package name.
//! [`ProcExpanderRegistry::select`] uses the resolved [`ProcMacroPackage`] to
//! choose a rule for each supported export.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use self::{files::Files, snapshot::Snapshot};
pub use self::{
    requirements::ProcMacroPackage,
    selection::{DisabledExpander, SelectedExpander},
};

mod bundle;
mod embedded;
mod expander_tests;
mod files;
mod manifest;
mod requirements;
mod selection;
mod snapshot;
#[cfg(test)]
mod tests;

/// Registry settings selected by the workspace loader.
/// The paths are resolved against the workspace root, and list order determines priority.
#[derive(Default)]
pub struct ProcExpanderRegistryOptions {
    pub bundles: Vec<PathBuf>,
    pub registries: Vec<PathBuf>,
    pub disable: Vec<DisabledExpander>,
}

/// The expander sources and overrides available to one workspace.
///
/// Lookup starts with individual bundles supplied by the workspace, then visits
/// its configured registries in order. The registry shipped with Rust Glancer
/// supplies the remaining exports. A workspace can disable an export across all sources.
pub struct ProcExpanderRegistry {
    workspace: PathBuf,
    bundles: Vec<Files>,
    registries: Vec<Snapshot>,
    disables: Vec<DisabledExpander>,
}

impl ProcExpanderRegistry {
    /// Open the configured indexes followed by the shipped index. The workspace root
    /// supplies the base for `path:` package selectors inside bundles and disable rules.
    pub fn load(workspace: &Path, options: ProcExpanderRegistryOptions) -> Result<Self> {
        let bundles = options.bundles.into_iter().map(Files::Directory).collect();
        let mut registries = Vec::new();
        for location in options.registries {
            let snapshot = Files::open(&location)
                .and_then(|files| Snapshot::open(&location.display().to_string(), files))
                .with_context(|| format!("open proc-macro registry {}", location.display()))?;
            registries.push(snapshot);
        }
        registries.push(Snapshot::open("central", Files::Embedded)?);
        Ok(Self {
            workspace: workspace.to_owned(),
            bundles,
            registries,
            disables: options.disable,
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
