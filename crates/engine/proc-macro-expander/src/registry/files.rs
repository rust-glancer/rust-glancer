//! File access for registry indexes, bundle manifests and expander rules.

use std::{
    collections::BTreeMap,
    fs,
    io::{Read as _, Write as _},
    path::{Component, Path, PathBuf},
};

use anyhow::{Context as _, Result};
use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;

pub(super) const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;
const CENTRAL: &[(&str, &str)] = include!(concat!(env!("OUT_DIR"), "/registry.rs"));

/// Where a registry or bundle gets its files. The bundled registry is a table in
/// the binary. A local registry can be a directory or a packed copy of the same
/// files. The index and manifests use the same relative paths in all three forms.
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

    pub(super) fn read(file: fs::File, limit: usize) -> Result<String> {
        anyhow::ensure!(
            file.metadata()?.is_file(),
            "expected a regular registry file"
        );
        let mut value = String::new();
        file.take((limit + 1) as u64).read_to_string(&mut value)?;
        anyhow::ensure!(value.len() <= limit, "registry file is too large");
        Ok(value)
    }

    /// Read a file relative to its bundle. An empty bundle path starts at the root,
    /// as when opening `index.toml`. Directory lookups also check where symlinks lead.
    pub(super) fn get(&self, bundle: &str, name: &str, limit: usize) -> Result<String> {
        for path in [bundle, name] {
            anyhow::ensure!(
                Path::new(path)
                    .components()
                    .all(|c| matches!(c, Component::Normal(_)))
                    && !path.contains('\\'),
                "invalid registry path {path}"
            );
        }
        anyhow::ensure!(!name.is_empty(), "empty registry filename");
        let relative = if bundle.is_empty() {
            name.to_owned()
        } else {
            format!("{bundle}/{name}")
        };
        match self {
            Self::Embedded => CENTRAL
                .binary_search_by_key(&relative.as_str(), |(k, _)| *k)
                .ok()
                .map(|i| CENTRAL[i].1.to_owned())
                .with_context(|| format!("missing embedded file {relative}")),
            Self::Archive(files) => {
                let value = files
                    .get(&relative)
                    .with_context(|| format!("missing snapshot file {relative}"))?;
                anyhow::ensure!(value.len() <= limit, "registry file is too large");
                Ok(value.clone())
            }
            Self::Directory(directory) => {
                // The workspace chooses the registry root. Follow symlinks before checking
                // the two boundaries so an indexed bundle stays under that root and each
                // rule stays inside the bundle that named it.
                let root = directory
                    .canonicalize()
                    .with_context(|| format!("open registry directory {}", directory.display()))?;
                let owner = root.join(bundle).canonicalize().with_context(|| {
                    format!("open bundle directory {}", root.join(bundle).display())
                })?;
                let path = owner
                    .join(name)
                    .canonicalize()
                    .with_context(|| format!("open {}", owner.join(name).display()))?;
                anyhow::ensure!(
                    owner.starts_with(&root) && path.starts_with(&owner),
                    "registry file escapes its bundle"
                );
                anyhow::ensure!(path.is_file(), "expected a regular registry file");
                Self::read(fs::File::open(&path)?, limit)
                    .with_context(|| format!("read {}", path.display()))
            }
        }
    }
}
