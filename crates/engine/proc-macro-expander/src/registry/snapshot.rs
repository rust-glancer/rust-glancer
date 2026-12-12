//! Registry indexes and the checks used when publishing a snapshot.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context as _, Result};
use rayon::iter::{IntoParallelRefIterator as _, ParallelIterator as _};
use rg_ir_model::ProcMacroKind;
use rg_text::Name;
use toml_edit::{Document, Item};

use super::{
    bundle::CheckedBundle,
    files::{Files, MAX_ARCHIVE_BYTES},
    manifest::{check_keys, string_list},
    requirements::{PackageSource, Requirements},
};

const MAX_INDEX_BYTES: usize = 8 * 1024 * 1024;

/// One registry's index and the files it points to. The index maps a Cargo
/// package name to bundle directories.
pub(super) struct Snapshot {
    pub(super) name: String,
    pub(super) files: Files,
    pub(super) index: BTreeMap<String, Vec<String>>,
    index_text: String,
}

impl Snapshot {
    pub(super) fn open(name: &str, files: Files) -> Result<Self> {
        let index_text = files.read_index(MAX_INDEX_BYTES)?;
        let doc = Document::parse(index_text.as_str())?;
        let table = doc.as_table();
        check_keys(table, &["format", "packages"])?;
        anyhow::ensure!(
            table.get("format").and_then(Item::as_integer) == Some(1),
            "unsupported registry index"
        );
        let index = table
            .get("packages")
            .and_then(Item::as_table_like)
            .context("missing registry packages")?
            .iter()
            .map(|(name, paths)| Ok((name.to_owned(), string_list(Some(paths), name)?)))
            .collect::<Result<_>>()?;
        Ok(Self {
            name: name.into(),
            files,
            index,
            index_text,
        })
    }

    /// Validate all bundles belonging to each requested package. Other bundles for
    /// that package can overlap the requested bundle's applicability.
    pub(super) fn visit_checked_bundles(
        &self,
        requested: &[String],
        mut visit: impl FnMut(&str, CheckedBundle) -> Result<()>,
    ) -> Result<()> {
        let paths: BTreeSet<_> = requested.iter().map(String::as_str).collect();
        let mut found = BTreeSet::new();
        let mut size = self.index_text.len();
        let mut files = BTreeSet::new();
        let checkout = match &self.files {
            Files::Directory(path) => Some(path.as_path()),
            _ => None,
        };
        let bundles: Vec<_> = self
            .index
            .iter()
            .filter(|(_, dirs)| {
                paths.is_empty() || dirs.iter().any(|dir| paths.contains(dir.as_str()))
            })
            .flat_map(|(package, dirs)| dirs.iter().map(move |dir| (package, dir)))
            .collect();

        // Compile in batches so we only keep a few dozen compiled bundles in memory.
        // Process results in index order so the first error is independent of scheduling.
        let mut current_package = None;
        let mut claims = PackageClaims::default();
        for batch in bundles.chunks(64) {
            let checked: Vec<_> = batch
                .par_iter()
                .map(|&(package, dir)| CheckedBundle::load(&self.files, dir, package))
                .collect();
            for (&(package, dir), result) in batch.iter().zip(checked) {
                let bundle = result.with_context(|| format!("check bundle {dir}"))?;
                if current_package != Some(package) {
                    current_package = Some(package);
                    claims = PackageClaims::default();
                }
                claims.record(dir, &bundle, checkout)?;
                for (name, contents) in &bundle.files {
                    size += contents.len();
                    anyhow::ensure!(size <= MAX_ARCHIVE_BYTES, "registry snapshot is too large");
                    anyhow::ensure!(
                        files.insert(format!("{dir}/{name}")),
                        "duplicate indexed file {dir}/{name}"
                    );
                }
                if paths.is_empty() || paths.contains(dir.as_str()) {
                    found.insert(dir.as_str());
                    visit(dir, bundle)?;
                }
            }
        }
        if let Some(unknown) = paths.difference(&found).next() {
            anyhow::bail!("unknown requested bundle {unknown}");
        }
        if paths.is_empty()
            && let Files::Archive(entries) = &self.files
        {
            anyhow::ensure!(
                entries.len() == files.len() + 1,
                "snapshot contains unindexed files"
            );
        }
        Ok(())
    }

    pub(super) fn packed_files(self) -> Result<BTreeMap<String, String>> {
        let mut files = BTreeMap::new();
        self.visit_checked_bundles(&[], |dir, bundle| {
            files.extend(
                bundle
                    .files
                    .into_iter()
                    .map(|(name, text)| (format!("{dir}/{name}"), text)),
            );
            Ok(())
        })?;
        files.insert("index.toml".to_owned(), self.index_text);
        Ok(files)
    }
}

/// Each export may have several rules as long as their applicability does not overlap.
#[derive(Default)]
struct PackageClaims {
    by_export: BTreeMap<(PackageSource, ProcMacroKind, Name), Vec<(String, Requirements)>>,
}

impl PackageClaims {
    fn record(&mut self, dir: &str, bundle: &CheckedBundle, checkout: Option<&Path>) -> Result<()> {
        let package = &bundle.package;
        // Local dependencies can be relative to a separate workspace. Resolve aliases
        // in this checkout when possible, otherwise compare the manifest paths as written.
        let source = match (&package.source, checkout) {
            (PackageSource::Path(manifest), Some(root)) => PackageSource::Path(
                root.join(manifest)
                    .canonicalize()
                    .unwrap_or_else(|_| manifest.clone()),
            ),
            (source, _) => source.clone(),
        };
        for rule in &bundle.rules {
            let entry = &rule.entry;
            let claimed = self
                .by_export
                .entry((source.clone(), entry.kind, entry.export.clone()))
                .or_default();
            for (previous, requirements) in claimed.iter() {
                if let Some(version) = requirements.overlap(&entry.requirements) {
                    anyhow::bail!(
                        "bundles {previous} and {dir} both claim {}::{} at {version}",
                        package.name,
                        entry.export
                    );
                }
            }
            claimed.push((dir.to_owned(), entry.requirements.clone()));
        }
        Ok(())
    }
}
