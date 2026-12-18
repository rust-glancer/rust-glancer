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

    // A registry can live under the workspace, for example in .rust-glancer/registry.
    // Resolve both sides of a path: match from the same directory as the editor.
    let workspace = match test_file.get("workspace_root") {
        Some(path) => root.join(path.as_str().context("expected a workspace_root path")?),
        None => root.to_owned(),
    };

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
        let export = case.check(&workspace, bundle).with_context(|| {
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
