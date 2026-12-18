use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use cargo_metadata::semver::{Version, VersionReq};
use rg_cfg_eval::CfgOptions;
use toml_edit::TableLike;

use super::manifest::string_list;

/// The Cargo package that defines a procedural macro, as resolved in this workspace.
///
/// A caller can write `#[derive(serde::Serialize)]` because `serde` re-exports
/// the derive. Its implementation lives in `serde_derive`. The registry uses
/// the version, source and build settings of `serde_derive` to choose its rule.
#[derive(Clone, Copy)]
pub struct ProcMacroPackage<'a> {
    pub name: &'a str,
    pub version: &'a Version,
    /// `crates-io` for crates.io, Cargo's source string for other registries or Git,
    /// and `None` for a path dependency.
    pub source: Option<&'a str>,
    /// Canonical path to the package's Cargo.toml, used to match a `path:` source.
    pub manifest: &'a Path,
    /// Cargo features and target cfg values used to select conditional exports.
    pub cfg: &'a CfgOptions,
}

/// A source named by a bundle or disable. For path dependencies, keep the
/// manifest path so `path:provider` and `path:provider/Cargo.toml` compare equally.
pub(super) enum PackageSource {
    Cargo(String),
    Path(PathBuf),
}

impl From<&str> for PackageSource {
    fn from(source: &str) -> Self {
        let Some(path) = source.strip_prefix("path:") else {
            return Self::Cargo(source.to_owned());
        };
        let mut manifest = PathBuf::from(path);
        if manifest.file_name().is_none_or(|name| name != "Cargo.toml") {
            manifest.push("Cargo.toml");
        }
        Self::Path(manifest)
    }
}

impl PackageSource {
    pub(super) fn matches(&self, workspace: &Path, package: &ProcMacroPackage<'_>) -> bool {
        match (self, package.source) {
            (Self::Cargo(source), Some(actual)) => source == actual,
            (Self::Path(manifest), None) => workspace
                .join(manifest)
                .canonicalize()
                .is_ok_and(|manifest| manifest == package.manifest),
            _ => false,
        }
    }
}

/// Conditions a Cargo package must meet for a bundle or export to apply.
/// Check the bundle first, then any additional conditions on individual exports.
#[derive(Default)]
pub(super) struct Requirements {
    version: Option<VersionReq>,
    features: Vec<String>,
    target: Vec<(String, String)>,
}

impl Requirements {
    pub(super) fn parse(table: &dyn TableLike) -> Result<Self> {
        let mut requirements = Self::default();
        if let Some(version) = table.get("version") {
            requirements.version = Some(VersionReq::parse(
                version.as_str().context("expected a version requirement")?,
            )?);
        }
        requirements.features = string_list(table.get("features"), "features")?;
        if let Some(target) = table.get("target") {
            for (key, value) in target
                .as_table_like()
                .context("expected target cfg table")?
                .iter()
            {
                anyhow::ensure!(key.starts_with("target_"), "expected target cfg key");
                let value = value.as_str().context("expected target cfg value")?;
                requirements.target.push((key.to_owned(), value.to_owned()));
            }
        }
        Ok(requirements)
    }

    pub(super) fn matches(&self, package: &ProcMacroPackage<'_>) -> bool {
        self.version
            .as_ref()
            .is_none_or(|r| r.matches(package.version))
            && self
                .features
                .iter()
                .all(|f| package.cfg.contains_key_value("feature", f))
            && self
                .target
                .iter()
                .all(|(k, v)| package.cfg.contains_key_value(k, v))
    }
}
