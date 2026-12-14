//! Workspace overrides and selection within one source.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use cargo_metadata::semver::VersionReq;
use rg_builtin_proc_macros::BuiltinProcMacro;
use rg_ir_model::ProcMacroKind;
use rg_std::MemorySize;
use rg_text::Name;

use super::{
    ProcExpanderRegistry, ProcMacroPackage,
    files::Files,
    manifest::{BundleManifest, BundleManifestHeader},
    requirements::PackageSource,
};
use crate::{ExpanderDefinition, ExpanderDocumentation};

/// The rule and hover documentation chosen for one macro export, along with
/// any built-in that can supplement the rule.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize)]
pub struct SelectedExpander {
    pub definition: Arc<ExpanderDefinition>,
    pub documentation: Arc<ExpanderDocumentation>,
    pub builtin: Option<BuiltinProcMacro>,
}

/// A workspace can turn off one export for a range of upstream Cargo versions.
pub struct DisabledExpander {
    package: String,
    source: PackageSource,
    version: VersionReq,
    kind: ProcMacroKind,
    export: Name,
}

impl DisabledExpander {
    pub fn new(
        package: &str,
        source: &str,
        version: &str,
        kind: &str,
        export: &str,
    ) -> Result<Self> {
        for (field, value) in [("package", package), ("source", source), ("export", export)] {
            anyhow::ensure!(
                !value.is_empty(),
                "expected a non-empty {field} in the disable rule"
            );
        }
        Ok(Self {
            package: package.into(),
            source: source.into(),
            version: version.parse().with_context(|| {
                format!("invalid version in disable rule for {package}::{export}")
            })?,
            kind: ProcMacroKind::try_from(kind)
                .with_context(|| format!("invalid kind in disable rule for {package}::{export}"))?,
            export: export.into(),
        })
    }
}

impl ProcExpanderRegistry {
    /// Earlier sources supply their exports first. If two bundles in the same source
    /// match an export that still needs a rule, the workspace reports the conflict.
    pub fn select(&self, package: ProcMacroPackage<'_>) -> Result<Vec<SelectedExpander>> {
        let disabled: Vec<_> = self
            .disables
            .iter()
            .filter(|rule| {
                rule.package == package.name
                    && rule.version.matches(package.version)
                    && rule.source.matches(&self.workspace, &package)
            })
            .collect();
        let mut selected = BTreeMap::new();
        let bundles = self.bundles.iter().map(|files| (files, ""));
        self.select_source(package, bundles, &disabled, &mut selected)
            .context("select from workspace bundles")?;
        for snapshot in &self.registries {
            let bundles = snapshot
                .index
                .get(package.name)
                .into_iter()
                .flatten()
                .map(|dir| (&snapshot.files, dir.as_str()));
            self.select_source(package, bundles, &disabled, &mut selected)
                .with_context(|| format!("select from registry {}", snapshot.name))?;
        }
        Ok(selected.into_values().collect())
    }

    fn select_source<'a>(
        &self,
        package: ProcMacroPackage<'_>,
        bundles: impl Iterator<Item = (&'a Files, &'a str)>,
        disabled: &[&DisabledExpander],
        selected: &mut BTreeMap<(ProcMacroKind, Name), SelectedExpander>,
    ) -> Result<()> {
        // Keep this source's claims separate so a workspace override can replace a rule
        // from another source while two matching bundles in this source report a conflict.
        let mut rules: BTreeMap<_, (_, &Files, &str)> = BTreeMap::new();
        for (files, dir) in bundles {
            let bundle_path = || files.bundle_path(dir);
            let bundle = files
                .open_bundle(dir)
                .with_context(|| format!("open bundle {}", bundle_path()))?;
            let header = BundleManifestHeader::open(&bundle)
                .with_context(|| format!("read bundle {}", bundle_path()))?;
            if !header.package.matches(&self.workspace, &package) {
                continue;
            }
            let manifest = BundleManifest::parse(&header.document, header.package)
                .with_context(|| format!("parse bundle {}", bundle_path()))?;
            let mut sources = BTreeMap::new();
            for entry in &manifest.macros {
                let key = (entry.kind, entry.export.clone());
                if selected.contains_key(&key)
                    || !entry.requirements.matches(&package)
                    || disabled
                        .iter()
                        .any(|rule| (rule.kind, &rule.export) == (key.0, &key.1))
                {
                    continue;
                }
                if let Some((_, previous_files, previous_dir)) = rules.get(&key) {
                    anyhow::bail!(
                        "conflicting expanders for {}::{} at {} in {} and {}",
                        package.name,
                        entry.export,
                        package.version,
                        previous_files.bundle_path(previous_dir),
                        bundle_path()
                    );
                }
                // Load a shared file only once, and only if at least one of its
                // exports is enabled for this package.
                let text = match sources.entry(&entry.rule_path) {
                    Entry::Occupied(source) => Arc::clone(source.get()),
                    Entry::Vacant(slot) => {
                        let text = manifest
                            .check_language()
                            .and_then(|()| bundle.read_rule(&entry.rule_path))
                            .with_context(|| {
                                format!(
                                    "read expander {}::{} in {}",
                                    package.name,
                                    entry.export,
                                    bundle_path()
                                )
                            })?;
                        Arc::clone(slot.insert(Arc::new(text)))
                    }
                };
                // A built-in belongs to the bundled rule for a crates.io
                // export. A workspace override takes precedence over both.
                let builtin =
                    if matches!(files, Files::Embedded) && package.source == Some("crates-io") {
                        BuiltinProcMacro::for_export(
                            package.name,
                            package.version,
                            entry.kind,
                            entry.export.as_str(),
                        )
                    } else {
                        None
                    };
                let expander = SelectedExpander {
                    definition: Arc::new(manifest.definition(entry, text)),
                    documentation: Arc::clone(&manifest.documentation),
                    builtin,
                };
                rules.insert(key, (expander, files, dir));
            }
        }
        for (key, (expander, files, dir)) in rules {
            tracing::debug!(
                package = package.name,
                version = %package.version,
                export = %key.1,
                bundle = %files.bundle_path(dir),
                "selected proc macro expander"
            );
            selected.insert(key, expander);
        }
        Ok(())
    }
}
