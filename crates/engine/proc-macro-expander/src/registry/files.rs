//! File access for registry indexes, bundle manifests and expander rules.

use std::{
    borrow::Cow,
    collections::BTreeMap,
    fs,
    io::Write as _,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result};
use rg_macro_expand::expander_limits::MAX_BYTES;
use rg_std::io::read_to_string_limited;
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

use super::embedded::{self, EmbeddedBundle};

pub(super) const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;

/// Where a registry gets its files. Embedded bundles are compressed individually.
/// Local registries use directories or a packed copy of the same files.
pub(super) enum Files {
    Embedded,
    Directory(PathBuf),
    Archive(BTreeMap<String, String>),
}

impl Files {
    pub(super) fn bundle_path(&self, dir: &str) -> String {
        match self {
            Self::Directory(root) => root.join(dir).display().to_string(),
            _ => dir.to_owned(),
        }
    }

    pub(super) fn open(path: &Path) -> Result<Self> {
        if path.is_dir() {
            return Ok(Self::Directory(path.to_owned()));
        }
        anyhow::ensure!(path.is_file(), "expected a regular registry snapshot");
        let archive = Self::read(fs::File::open(path)?, MAX_ARCHIVE_BYTES)?;
        Ok(Self::Archive(serde_json::from_str(&archive)?))
    }

    pub(super) fn read_index(&self, limit: usize) -> Result<String> {
        if matches!(self, Self::Embedded) {
            anyhow::ensure!(embedded::INDEX.len() <= limit, "registry file is too large");
            return Ok(embedded::INDEX.to_owned());
        }
        self.open_bundle("")?.get("index.toml", limit)
    }

    /// An empty path opens an external registry's root or a standalone bundle.
    pub(super) fn open_bundle<'a>(&'a self, directory: &'a str) -> Result<BundleFiles<'a>> {
        Self::check_relative_path(directory)?;
        match self {
            Self::Embedded => Ok(BundleFiles::Entries {
                files: Cow::Owned(EmbeddedBundle::open(directory)?),
                prefix: "",
            }),
            Self::Archive(files) => Ok(BundleFiles::Entries {
                files: Cow::Borrowed(files),
                prefix: directory,
            }),
            Self::Directory(root) => {
                // Follow symlinks within the registry. A bundle may only read the
                // files under its resolved directory, which must stay in the root.
                let root = root
                    .canonicalize()
                    .with_context(|| format!("open registry directory {}", root.display()))?;
                let owner = root.join(directory).canonicalize().with_context(|| {
                    format!("open bundle directory {}", root.join(directory).display())
                })?;
                anyhow::ensure!(owner.starts_with(&root), "bundle escapes its registry");
                Ok(BundleFiles::Directory(owner))
            }
        }
    }

    pub(super) fn write_archive(
        destination: &Path,
        files: &BTreeMap<String, String>,
    ) -> Result<String> {
        let data = serde_json::to_vec(files)?;
        anyhow::ensure!(
            data.len() <= MAX_ARCHIVE_BYTES,
            "packed registry is too large"
        );
        let parent = destination
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        fs::create_dir_all(parent)?;
        let mut temp = NamedTempFile::new_in(parent)?;
        temp.write_all(&data)?;
        temp.as_file().sync_all()?;
        temp.persist(destination)?;
        Ok(hex::encode(Sha256::digest(&data)))
    }

    fn read(file: fs::File, limit: usize) -> Result<String> {
        anyhow::ensure!(
            file.metadata()?.is_file(),
            "expected a regular registry file"
        );
        Ok(read_to_string_limited(file, limit as u64)?)
    }

    fn check_relative_path(path: &str) -> Result<()> {
        anyhow::ensure!(
            Path::new(path)
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
                && !path.contains('\\'),
            "invalid registry path {path}"
        );
        Ok(())
    }
}

/// An opened bundle owns its decoded files or refers to their original source.
/// Use the same bundle for the manifest and its rules so reads share one decode.
pub(super) enum BundleFiles<'a> {
    Directory(PathBuf),
    Entries {
        files: Cow<'a, BTreeMap<String, String>>,
        prefix: &'a str,
    },
}

impl BundleFiles<'_> {
    pub(super) fn read_rule(&self, path: &str) -> Result<String> {
        anyhow::ensure!(path.ends_with(".rge"), "rule file needs the .rge extension");
        self.get(path, MAX_BYTES)
    }

    pub(super) fn get(&self, name: &str, limit: usize) -> Result<String> {
        Files::check_relative_path(name)?;
        anyhow::ensure!(!name.is_empty(), "empty registry filename");
        match self {
            Self::Entries { files, prefix } => {
                let relative = if prefix.is_empty() {
                    Cow::Borrowed(name)
                } else {
                    Cow::Owned(format!("{prefix}/{name}"))
                };
                let value = files
                    .get(relative.as_ref())
                    .with_context(|| format!("missing registry file {relative}"))?;
                anyhow::ensure!(value.len() <= limit, "registry file is too large");
                Ok(value.clone())
            }
            Self::Directory(owner) => {
                let path = owner
                    .join(name)
                    .canonicalize()
                    .with_context(|| format!("open {}", owner.join(name).display()))?;
                anyhow::ensure!(path.starts_with(owner), "registry file escapes its bundle");
                anyhow::ensure!(path.is_file(), "expected a regular registry file");
                Files::read(fs::File::open(&path)?, limit)
                    .with_context(|| format!("read {}", path.display()))
            }
        }
    }
}
