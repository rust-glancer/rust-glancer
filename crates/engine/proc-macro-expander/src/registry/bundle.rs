//! Load rule text for workspace selection or compile a checked bundle for registry tools.

use std::{collections::BTreeMap, mem, sync::Arc};

use anyhow::{Context as _, Result};

use super::{
    files::Files,
    manifest::{BundleManifest, BundleManifestHeader, BundlePackage, MacroEntry},
};
use crate::{ExpanderDefinition, ProcExpander, language::RuleFile};

/// One checked export, ready to run all of its test cases.
pub(super) struct CheckedRule {
    pub(super) entry: MacroEntry,
    pub(super) definition: ExpanderDefinition,
    pub(super) expander: ProcExpander,
}

/// Shared validation for registry check and pack. Keep the original file text for the archive.
pub(super) struct CheckedBundle {
    pub(super) package: BundlePackage,
    pub(super) rules: Vec<CheckedRule>,
    pub(super) files: BTreeMap<String, String>,
}

impl CheckedBundle {
    pub(super) fn load(files: &Files, dir: &str, package: &str) -> Result<Self> {
        let bundle = files.open_bundle(dir)?;
        let BundleManifestHeader {
            document,
            package: applies,
        } = BundleManifestHeader::open(&bundle)?;
        anyhow::ensure!(applies.name == package, "wrong indexed package in {dir}");
        let mut manifest = BundleManifest::parse(&document, applies)?;
        manifest.check_language()?;
        anyhow::ensure!(!manifest.macros.is_empty(), "bundle has no exports");
        let mut contents = BTreeMap::from([("bundle.toml".to_owned(), document.raw().to_owned())]);
        let mut bytes = 0;
        let mut rules = Vec::new();
        // Validate every row, including exports disabled by this machine's cfg.
        let mut by_file = BTreeMap::<_, Vec<_>>::new();
        for entry in mem::take(&mut manifest.macros) {
            by_file
                .entry(entry.rule_path.clone())
                .or_default()
                .push(entry);
        }
        for (path, entries) in by_file {
            let text = bundle.read_rule(&path)?;
            bytes += text.len();
            anyhow::ensure!(bytes <= 4 * 1024 * 1024, "bundle is too large");
            let file = RuleFile::parse(&text, manifest.edition).with_context(|| {
                if let [entry] = entries.as_slice() {
                    format!("invalid expander {} in {path}", entry.export)
                } else {
                    format!("invalid shared expander file {path}")
                }
            })?;
            file.check_exports(entries.iter().map(|entry| entry.export.as_str()))
                .with_context(|| format!("invalid exports in {path}"))?;
            let source = Arc::new(text);
            for entry in entries {
                let definition = manifest.definition(&entry, Arc::clone(&source));
                let expander = ProcExpander::from_file(&definition, &file)
                    .with_context(|| format!("invalid expander {} in {path}", entry.export))?;
                rules.push(CheckedRule {
                    entry,
                    definition,
                    expander,
                });
            }
            contents.insert(path, source.as_ref().clone());
        }
        Ok(Self {
            package: manifest.package,
            rules,
            files: contents,
        })
    }
}
