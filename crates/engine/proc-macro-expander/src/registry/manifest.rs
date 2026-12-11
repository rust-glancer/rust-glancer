//! Fields read from `bundle.toml`. Selection checks package requirements before
//! reading the export metadata. Packing saves the original manifest alongside the rules.

use std::{collections::BTreeSet, path::Path, sync::Arc};

use anyhow::{Context as _, Result};
use rg_arena::Arena;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::expander_limits::MAX_BYTES;
use rg_text::{Name, RustEdition};
use toml_edit::{ArrayOfTables, Document, Item, TableLike};

use super::{
    files::BundleFiles,
    requirements::{PackageSource, ProcMacroPackage, Requirements},
};
use crate::{ExpanderDefinition, ExpanderDocumentation, descriptions::DescriptionNames};

/// The package and settings a bundle covers before per-export requirements.
pub(super) struct BundlePackage {
    pub(super) name: String,
    pub(super) source: PackageSource,
    requirements: Requirements,
}

impl BundlePackage {
    fn parse(document: &Document<String>) -> Result<Self> {
        let applies = document
            .get("applies")
            .and_then(Item::as_table_like)
            .context("missing [applies]")?;
        check_keys(
            applies,
            &["package", "source", "version", "features", "target"],
        )?;
        anyhow::ensure!(
            applies.contains_key("version"),
            "missing upstream version requirement"
        );
        Ok(Self {
            name: string(applies, "package")?.into(),
            source: string(applies, "source")?.into(),
            requirements: Requirements::parse(applies)?,
        })
    }

    pub(super) fn matches(&self, workspace: &Path, package: &ProcMacroPackage<'_>) -> bool {
        self.name == package.name
            && self.source.matches(workspace, package)
            && self.requirements.matches(package)
    }
}

/// The parsed TOML and the package requirements used to decide whether to read the exports.
pub(super) struct BundleManifestHeader {
    pub(super) document: Document<String>,
    pub(super) package: BundlePackage,
}

impl BundleManifestHeader {
    pub(super) fn open(files: &BundleFiles<'_>) -> Result<Self> {
        let document = Document::parse(files.get("bundle.toml", MAX_BYTES)?)
            .context("parse bundle manifest")?;
        let package = BundlePackage::parse(&document)?;
        Ok(Self { document, package })
    }
}

/// One macro entry that applies to the package being loaded.
pub(super) struct MacroEntry {
    pub(super) export: Name,
    pub(super) kind: ProcMacroKind,
    pub(super) rule_path: String,
    pub(super) requirements: Requirements,
}

impl MacroEntry {
    pub(super) fn read_rule(&self, files: &BundleFiles<'_>) -> Result<String> {
        anyhow::ensure!(
            self.rule_path.ends_with(".rge"),
            "rule file needs the .rge extension"
        );
        files.get(&self.rule_path, MAX_BYTES)
    }
}

pub(super) struct BundleManifest {
    pub(super) package: BundlePackage,
    language: String,
    pub(super) edition: RustEdition,
    description_names: Arc<DescriptionNames>,
    pub(super) documentation: Arc<ExpanderDocumentation>,
    pub(super) macros: Vec<MacroEntry>,
}

impl BundleManifest {
    pub(super) fn definition(&self, entry: &MacroEntry, rules: String) -> ExpanderDefinition {
        ExpanderDefinition {
            description_names: Arc::clone(&self.description_names),
            export: entry.export.clone(),
            kind: entry.kind,
            edition: self.edition,
            rules,
        }
    }

    pub(super) fn check_language(&self) -> Result<()> {
        anyhow::ensure!(
            self.language == "1.0",
            "unsupported expander-language {:?}, expected 1.0",
            self.language
        );
        Ok(())
    }

    fn macro_tables(document: &Document<String>) -> Result<&ArrayOfTables> {
        let macros = document
            .get("macros")
            .and_then(Item::as_array_of_tables)
            .context("missing [[macros]]")?;
        anyhow::ensure!(macros.len() <= 128, "too many exports in bundle");
        Ok(macros)
    }

    /// Read the export metadata. Selection looks up rule text for exports that match
    /// the package and are enabled.
    pub(super) fn parse(document: &Document<String>, package: BundlePackage) -> Result<Self> {
        let table = document.as_table();
        check_keys(
            table,
            &[
                "format",
                "expander-language",
                "id",
                "release",
                "edition",
                "applies",
                "macros",
                "descriptions",
            ],
        )?;
        anyhow::ensure!(
            table.get("format").and_then(Item::as_integer) == Some(1),
            "unsupported bundle format"
        );
        let language = table
            .get("expander-language")
            .map(|value| {
                value
                    .as_str()
                    .context("expected an expander-language string")
            })
            .transpose()?
            .unwrap_or("1.0")
            .to_owned();
        let edition = match string(table, "edition")? {
            "2015" => RustEdition::Edition2015,
            "2018" => RustEdition::Edition2018,
            "2021" => RustEdition::Edition2021,
            "2024" => RustEdition::Edition2024,
            _ => anyhow::bail!("unknown Rust edition"),
        };

        let mut descriptions = Vec::new();
        if let Some(value) = table.get("descriptions") {
            for (key, value) in value.as_table().context("expected [descriptions]")?.iter() {
                let markdown = value
                    .as_str()
                    .context("description must be Markdown text")?;
                anyhow::ensure!(!markdown.trim().is_empty(), "empty description {key}");
                descriptions.push((key.to_owned(), markdown.to_owned()));
            }
        }
        // Split the rows in manifest order so each name and its Markdown get the same ID.
        // Expansion depends on the names. Hover can load the wording separately.
        let (description_names, documentation) = descriptions.into_iter().unzip();

        let mut macros = Vec::new();
        let mut seen = BTreeSet::new();
        for entry in Self::macro_tables(document)? {
            check_keys(
                entry,
                &["kind", "export", "rules", "version", "features", "target"],
            )?;
            let requirements = package
                .requirements
                .clone()
                .and(Requirements::parse(entry)?);
            let export = Name::new(string(entry, "export")?);
            let kind = ProcMacroKind::try_from(string(entry, "kind")?)?;
            anyhow::ensure!(
                seen.insert((kind, export.clone())),
                "duplicate export {export}"
            );
            macros.push(MacroEntry {
                export,
                kind,
                rule_path: string(entry, "rules")?.into(),
                requirements,
            });
        }
        Ok(Self {
            package,
            language,
            edition,
            description_names: Arc::new(DescriptionNames::from_vec(description_names)),
            documentation: Arc::new(ExpanderDocumentation(Arena::from_vec(documentation))),
            macros,
        })
    }
}

pub(super) fn string<'a>(table: &'a dyn TableLike, key: &str) -> Result<&'a str> {
    table
        .get(key)
        .and_then(Item::as_str)
        .filter(|s| !s.is_empty())
        .with_context(|| format!("expected string {key}"))
}

pub(super) fn string_list(item: Option<&Item>, key: &str) -> Result<Vec<String>> {
    let Some(item) = item else {
        return Ok(Vec::new());
    };
    item.as_array()
        .with_context(|| format!("expected a list of strings for {key}"))?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .with_context(|| format!("expected a string in {key}"))
        })
        .collect()
}

pub(super) fn check_keys(table: &dyn TableLike, allowed: &[&str]) -> Result<()> {
    for (key, _) in table.iter() {
        anyhow::ensure!(allowed.contains(&key), "unknown manifest key {key}");
    }
    Ok(())
}
