//! Load rule text for workspace selection or compile a checked bundle for registry tools.

use std::{collections::BTreeMap, mem};

use anyhow::{Context as _, Result};

use super::{
    files::Files,
    manifest::{BundleManifest, BundleManifestHeader, BundlePackage, MacroEntry},
};
use crate::{ExpanderDefinition, ProcExpander};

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
        for entry in mem::take(&mut manifest.macros) {
            if !contents.contains_key(&entry.rule_path) {
                let text = entry.read_rule(&bundle)?;
                bytes += text.len();
                anyhow::ensure!(bytes <= 4 * 1024 * 1024, "bundle is too large");
                contents.insert(entry.rule_path.clone(), text);
            }
            let definition = manifest.definition(&entry, contents[&entry.rule_path].clone());
            let expander = ProcExpander::compile(&definition).with_context(|| {
                format!("invalid expander {} in {}", entry.export, entry.rule_path)
            })?;
            rules.push(CheckedRule {
                entry,
                definition,
                expander,
            });
        }
        Ok(Self {
            package: manifest.package,
            rules,
            files: contents,
        })
    }
}
