//! Expander tests run by `rust-glancer registry check`. A bundle's `test_cases.toml`
//! pairs macro invocations with the generated Rust, reads and hover notes they
//! should produce.

use std::{collections::BTreeSet, fs, path::Path};

use anyhow::{Context as _, Result};
use toml_edit::{Document, Item};

use self::case::TestCase;
use super::{bundle::CheckedBundle, snapshot::Snapshot};

mod case;
mod input;

pub(super) fn run(root: &Path, snapshot: &Snapshot, bundles: &[String]) -> Result<usize> {
    let mut count = 0;
    snapshot.visit_checked_bundles(bundles, |dir, bundle| {
        count += run_bundle(root, &bundle, dir)
            .with_context(|| format!("run expander tests in {dir}"))?;
        Ok(())
    })?;
    Ok(count)
}

fn run_bundle(root: &Path, bundle: &CheckedBundle, dir: &str) -> Result<usize> {
    let path = root.join(dir).join("test_cases.toml");
    let source = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let test_file = Document::parse(source).context("parse test_cases.toml")?;
    check_upstream_version(root, Path::new(dir), &bundle.package.name, &test_file)?;

    // A feature-gated export needs a case that enables it.
    let mut untested: BTreeSet<_> = bundle
        .rules
        .iter()
        .map(|rule| (rule.entry.export.clone(), rule.entry.kind))
        .collect();
    let cases = test_file
        .get("case")
        .and_then(Item::as_array_of_tables)
        .context("expected [[case]]")?;
    for (index, table) in cases.iter().enumerate() {
        let case = TestCase {
            table,
            defaults: test_file.as_table(),
        };
        let export = case.check(root, bundle).with_context(|| {
            match table.get("name").and_then(Item::as_str) {
                Some(name) => format!("test case {name:?}"),
                None => format!("test case {}", index + 1),
            }
        })?;
        untested.remove(&export);
    }
    anyhow::ensure!(untested.is_empty(), "untested exports: {untested:?}");
    Ok(cases.len())
}

fn check_upstream_version(
    root: &Path,
    bundle_path: &Path,
    package: &str,
    test_file: &Document<String>,
) -> Result<()> {
    // The central registry mirrors expanders/<bundle> under upstream/<bundle>.
    // A checkout that indexes bundles directly from its root uses the same relative path.
    let witness = root
        .join("upstream")
        .join(bundle_path.strip_prefix("expanders").unwrap_or(bundle_path))
        .join("Cargo.lock");
    anyhow::ensure!(
        witness.is_file()
            || test_file
                .get("editor_only_reason")
                .and_then(Item::as_str)
                .is_some_and(|s| !s.trim().is_empty()),
        "expected a locked upstream caller or an editor_only_reason"
    );
    // A refreshed lock must not silently discard the release used to establish the
    // test cases. Cargo.lock names the defining package even when the caller imports a facade.
    if witness.is_file()
        && let Some(version) = test_file.get("version")
    {
        let version = version.as_str().context("expected an upstream version")?;
        let lock = Document::parse(fs::read_to_string(&witness)?)?;
        let packages = lock
            .get("package")
            .and_then(Item::as_array_of_tables)
            .context("expected Cargo.lock packages")?;
        anyhow::ensure!(
            packages.iter().any(|p| {
                p.get("name").and_then(Item::as_str) == Some(package)
                    && p.get("version").and_then(Item::as_str) == Some(version)
            }),
            "upstream Cargo.lock needs {package} {version}"
        );
    }
    Ok(())
}
