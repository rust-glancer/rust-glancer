use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
};

use anyhow::{Context as _, Result};
use cargo_metadata::semver::{Prerelease, Version, VersionReq};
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
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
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
/// An export inherits the bundle's version range, features and target settings,
/// and can narrow them. Each version range keeps Cargo's own prerelease rules.
#[derive(Clone, Default)]
pub(super) struct Requirements {
    versions: Vec<VersionReq>,
    features: Vec<String>,
    target: Vec<(String, String)>,
}

impl Requirements {
    pub(super) fn parse(table: &dyn TableLike) -> Result<Self> {
        let mut requirements = Self::default();
        if let Some(version) = table.get("version") {
            requirements.versions.push(VersionReq::parse(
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

    pub(super) fn and(mut self, other: Self) -> Self {
        self.versions.extend(other.versions);
        self.features.extend(other.features);
        self.target.extend(other.target);
        self
    }

    pub(super) fn matches(&self, package: &ProcMacroPackage<'_>) -> bool {
        self.versions.iter().all(|r| r.matches(package.version))
            && self
                .features
                .iter()
                .all(|f| package.cfg.contains_key_value("feature", f))
            && self
                .target
                .iter()
                .all(|(k, v)| package.cfg.contains_key_value(k, v))
    }

    /// Find an upstream version for which two bundles could both claim an export.
    /// A package can enable the features required by both rules, and a target can
    /// have several `target_feature` values. Requiring two different values of
    /// `target_os`, on the other hand, rules out an overlap.
    pub(super) fn overlap(&self, other: &Self) -> Option<Version> {
        let mut single_values = BTreeMap::new();
        for (key, value) in self.target.iter().chain(&other.target) {
            if matches!(
                key.as_str(),
                "target_abi"
                    | "target_arch"
                    | "target_endian"
                    | "target_env"
                    | "target_os"
                    | "target_pointer_width"
                    | "target_vendor"
            ) && single_values
                .insert(key, value)
                .is_some_and(|previous| previous != value)
            {
                return None;
            }
        }

        // Between comparator boundaries Cargo's answer stays the same. Try the boundary
        // itself and the next patch, minor and major to cover >1.2.3, >1.2 and >1.
        let claimed = self.versions.iter().chain(&other.versions);
        let mut versions = BTreeSet::from([Version::new(0, 0, 0)]);
        for c in claimed.clone().flat_map(|r| &r.comparators) {
            let major = c.major;
            let minor = c.minor.unwrap_or(0);
            let patch = c.patch.unwrap_or(0);
            let base = Version::new(major, minor, patch);
            if !c.pre.is_empty() {
                // Cargo admits prereleases only at a tuple explicitly mentioned with a
                // prerelease tag. "0" is the first tag and "alpha.0" follows "alpha".
                for pre in [
                    "0".parse().expect("valid prerelease"),
                    c.pre.clone(),
                    Prerelease::new(&format!("{}.0", c.pre)).expect("valid extended prerelease"),
                ] {
                    versions.insert(Version {
                        pre,
                        ..base.clone()
                    });
                }
            }
            versions.insert(base);
            if let Some(next) = patch.checked_add(1) {
                versions.insert(Version::new(major, minor, next));
            }
            if let Some(next) = minor.checked_add(1) {
                versions.insert(Version::new(major, next, 0));
            }
            if let Some(next) = major.checked_add(1) {
                versions.insert(Version::new(next, 0, 0));
            }
        }
        versions
            .into_iter()
            .find(|v| claimed.clone().all(|r| r.matches(v)))
    }
}
