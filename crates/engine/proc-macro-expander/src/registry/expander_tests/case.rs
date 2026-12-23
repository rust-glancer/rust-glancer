use std::path::Path;

use anyhow::{Context as _, Result};
use cargo_metadata::semver::Version;
use rg_cfg_eval::{CfgEvaluator, CfgOptions};
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::ExpansionParseKind;
use rg_text::Name;
use toml_edit::{Item, Table};

use super::input::TestInput;
use crate::{
    ExpanderContext, ExpanderDefinition, ExpanderDependencies, ExpanderInput, ExpanderResult,
    ProcExpander,
    registry::{ProcMacroPackage, bundle::CheckedBundle, requirements::PackageSource},
};

/// A test case gives one macro invocation and the result its expander should
/// produce. Cases share the Cargo settings at the top of `test_cases.toml`
/// and can override them for a specific version, feature or target.
pub(super) struct TestCase<'a> {
    pub(super) table: &'a Table,
    pub(super) defaults: &'a Table,
}

impl TestCase<'_> {
    pub(super) fn check(
        &self,
        root: &Path,
        bundle: &CheckedBundle,
    ) -> Result<(Name, ProcMacroKind)> {
        let version = Version::parse(
            self.setting("version")
                .and_then(Item::as_str)
                .context("expected an upstream version")?,
        )?;
        let cfg = self.cfg()?;
        let source = self
            .setting("source")
            .map(|v| v.as_str().context("invalid test source"))
            .transpose()?
            .unwrap_or("crates-io");
        let source_id = PackageSource::from(source);
        let (cargo_source, manifest) = match &source_id {
            PackageSource::Cargo(source) => (Some(source.as_str()), root.to_path_buf()),
            PackageSource::Path(manifest) => (
                None,
                root.join(manifest).canonicalize().with_context(|| {
                    format!("open test package manifest {}", manifest.display())
                })?,
            ),
        };
        let package = &bundle.package.name;
        let identity = ProcMacroPackage {
            name: package,
            version: &version,
            source: cargo_source,
            manifest: &manifest,
            cfg: &cfg,
        };
        let export = Name::new(
            self.table
                .get("export")
                .and_then(Item::as_str)
                .context("expected export")?,
        );
        anyhow::ensure!(
            bundle.package.matches(root, &identity),
            "bundle does not apply to {package} {version} from {source}"
        );
        let rule = bundle
            .rules
            .iter()
            .find(|rule| rule.entry.export == export && rule.entry.requirements.matches(&identity))
            .with_context(|| format!("no expander for {package} {version} {export}"))?;
        self.check_expansion(&rule.definition, &rule.expander, &cfg)
            .with_context(|| format!("test expander {export}"))?;
        Ok((export, rule.entry.kind))
    }

    fn setting(&self, key: &str) -> Option<&Item> {
        self.table.get(key).or_else(|| self.defaults.get(key))
    }

    fn cfg(&self) -> Result<CfgOptions> {
        // An explicit target fully describes this case, independently of the CI host.
        let mut cfg = if let Some(target) = self.setting("target") {
            let mut cfg = CfgOptions::default();
            for (key, value) in target
                .as_table_like()
                .context("expected test target")?
                .iter()
            {
                cfg.insert_key_value(key, value.as_str().context("expected target value")?);
            }
            cfg
        } else {
            CfgOptions::current_host()
        };
        if let Some(features) = self.setting("features") {
            for feature in features.as_array().context("expected test features")? {
                cfg.insert_key_value(
                    "feature",
                    feature.as_str().context("expected feature name")?,
                );
            }
        }
        Ok(cfg)
    }

    /// A `miss` expects that no arm matched. An `unknown` case expects a matching
    /// arm with no generated Rust, so we still check any reads and hover notes.
    /// An `opaque` case checks the result type in place of generated Rust.
    fn check_expansion(
        &self,
        definition: &ExpanderDefinition,
        expander: &ProcExpander,
        cfg: &CfgOptions,
    ) -> Result<()> {
        let input_text = TestInput {
            owner: self
                .table
                .get("input")
                .and_then(Item::as_str)
                .context("expected Rust input")?,
            arguments: self.table.get("args").and_then(Item::as_str).unwrap_or(""),
        };
        let (owner, args) = input_text.token_trees()?;
        let site = owner.top_subtree().delimiter.open;
        let input = match definition.kind {
            ProcMacroKind::Derive => ExpanderInput::Derive(&owner),
            ProcMacroKind::Attribute => ExpanderInput::Attribute {
                arguments: &args,
                owner: &owner,
            },
            ProcMacroKind::FunctionLike => ExpanderInput::Function(&owner),
        };
        // Use the Rust names on the left, as in `dependencies = { scale = "parity-scale-codec" }`.
        let mut dependencies = ExpanderDependencies::default();
        if let Some(table) = self.setting("dependencies") {
            for (name, package) in table
                .as_table_like()
                .context("expected dependency table")?
                .iter()
            {
                dependencies.insert(
                    name.into(),
                    package.as_str().context("expected package name")?.into(),
                );
            }
        }
        let context = ExpanderContext {
            cfg: Some(CfgEvaluator::new(cfg, false)),
            dependencies: Some(&dependencies),
        };
        let result = expander.expand(input, site, context)?;
        if self.table.get("miss").and_then(Item::as_bool) == Some(true) {
            anyhow::ensure!(result.is_none(), "expected an unmatched invocation");
            return Ok(());
        }
        let result = result.context("no arm matched")?;
        let roles = result
            .reads
            .iter()
            .map(|role| input_text.role_spelling(role))
            .collect::<Result<Vec<_>>>()?;
        let expected_roles = self.strings("reads")?;
        anyhow::ensure!(
            roles == expected_roles,
            "expected {expected_roles:?}, got {roles:?}"
        );
        let notes = result
            .notes
            .iter()
            .map(|note| input_text.note_spelling(note, definition))
            .collect::<Result<Vec<_>>>()?;
        let expected_notes = self.strings("notes")?;
        anyhow::ensure!(
            notes == expected_notes,
            "expected notes {expected_notes:?}, got {notes:?}"
        );
        if let Some(forward) = self.table.get("forward").and_then(Item::as_bool) {
            anyhow::ensure!(
                result.forwards_owner() == forward,
                "expected forward = {forward}"
            );
        }
        if self.table.get("unknown").and_then(Item::as_bool) == Some(true) {
            anyhow::ensure!(
                matches!(result.output, ExpanderResult::Unknown),
                "expected an unknown result"
            );
        } else {
            let kind = match self
                .table
                .get("position")
                .map(|p| p.as_str().context("invalid position"))
                .transpose()?
            {
                None if definition.kind == ProcMacroKind::FunctionLike => ExpansionParseKind::Expr,
                None | Some("items") => ExpansionParseKind::Items,
                Some("statements") => ExpansionParseKind::Statements,
                Some("expression") => ExpansionParseKind::Expr,
                Some("pattern") => ExpansionParseKind::Pattern,
                Some("type") => ExpansionParseKind::Type,
                Some(position) => anyhow::bail!("unknown test position {position}"),
            };
            let checks_opaque = self.table.get("opaque").and_then(Item::as_bool) == Some(true);
            let output = result
                .parse(kind)
                .output
                .context("invalid expander output")?;
            let syntax = match (output, checks_opaque) {
                (ExpanderResult::Rust(syntax), false) | (ExpanderResult::Opaque(syntax), true) => {
                    syntax
                }
                (ExpanderResult::Opaque(ty), false) => anyhow::bail!(
                    "expected generated Rust, got opaque type {}",
                    ty.parse.syntax_node().text()
                ),
                (_, true) => anyhow::bail!("expected an opaque result type"),
                (ExpanderResult::Unknown, false) => anyhow::bail!("expected generated Rust"),
            };
            let text: String = syntax
                .parse
                .syntax_node()
                .text()
                .to_string()
                .split_whitespace()
                .collect();
            for fact in self.strings("contains")? {
                anyhow::ensure!(text.contains(fact), "missing {fact} in {text}");
            }
            for fact in self.strings("excludes")? {
                anyhow::ensure!(!text.contains(fact), "unexpected {fact} in {text}");
            }
        }
        Ok(())
    }

    fn strings(&self, key: &str) -> Result<Vec<&str>> {
        let Some(item) = self.table.get(key) else {
            return Ok(Vec::new());
        };
        item.as_array()
            .context("expected list")?
            .iter()
            .map(|v| v.as_str().context("expected string"))
            .collect()
    }
}
