//! Registry indexes and the checks used when publishing a snapshot.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};
use rayon::iter::{IntoParallelRefIterator as _, ParallelIterator as _};
use toml_edit::{Document, Item};

use super::{
    bundle::CheckedBundle,
    files::{Files, MAX_ARCHIVE_BYTES},
    manifest::{check_keys, string_list},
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

    /// Compile and validate the requested bundles in index order. An empty
    /// request covers the entire snapshot.
    pub(super) fn visit_checked_bundles(
        &self,
        requested: &[String],
        mut visit: impl FnMut(&str, CheckedBundle) -> Result<()>,
    ) -> Result<()> {
        let mut pending: BTreeSet<_> = requested.iter().map(String::as_str).collect();
        let mut size = self.index_text.len();
        let mut files = BTreeSet::new();
        let bundles: Vec<_> = self
            .index
            .iter()
            .flat_map(|(package, dirs)| dirs.iter().map(move |dir| (package, dir)))
            .filter(|(_, dir)| requested.is_empty() || pending.contains(dir.as_str()))
            .collect();

        // Compile in batches so we only keep a few dozen compiled bundles in memory.
        // Process results in index order so the first error is independent of scheduling.
        for batch in bundles.chunks(64) {
            let checked: Vec<_> = batch
                .par_iter()
                .map(|&(package, dir)| CheckedBundle::load(&self.files, dir, package))
                .collect();
            for (&(_, dir), result) in batch.iter().zip(checked) {
                let bundle = result.with_context(|| format!("check bundle {dir}"))?;
                for (name, contents) in &bundle.files {
                    size += contents.len();
                    anyhow::ensure!(size <= MAX_ARCHIVE_BYTES, "registry snapshot is too large");
                    anyhow::ensure!(
                        files.insert(format!("{dir}/{name}")),
                        "duplicate indexed file {dir}/{name}"
                    );
                }
                pending.remove(dir.as_str());
                visit(dir, bundle)?;
            }
        }
        if let Some(unknown) = pending.first() {
            anyhow::bail!("unknown requested bundle {unknown}");
        }
        if requested.is_empty()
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
