use std::{path::Path, sync::Arc};

use pest_meta::{
    parser::{self, Rule},
    validator,
};
use syn::{Attribute, Expr, ExprLit, Lit, Meta};

use crate::BuiltinError;

pub(super) struct GrammarRule {
    pub(super) name: String,
    pub(super) docs: String,
}

pub(super) struct Grammar {
    pub(super) docs: String,
    pub(super) rules: Vec<GrammarRule>,
    pub(super) uses_eoi: bool,
}

impl Grammar {
    /// Join the grammar fragments in attribute order, including a mix of inline and file inputs.
    /// Pest checks the package root first and `src/` second for a relative file path.
    pub(super) fn load(
        attrs: &[Attribute],
        package_root: &Path,
        mut read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> Result<Self, BuiltinError> {
        let mut text = None;
        for attr in attrs {
            let from_file = attr.path().is_ident("grammar");
            if !from_file && !attr.path().is_ident("grammar_inline") {
                continue;
            }
            let Meta::NameValue(meta) = &attr.meta else {
                return Err(BuiltinError::Unsupported);
            };
            let Expr::Lit(ExprLit {
                lit: Lit::Str(value),
                ..
            }) = &meta.value
            else {
                return Err(BuiltinError::Unsupported);
            };
            let value = value.value();
            let text = text.get_or_insert_with(String::new);
            if from_file {
                let path = Path::new(&value);
                let mut source = read(&package_root.join(path)).map_err(BuiltinError::Read)?;
                if source.is_none() && path.is_relative() {
                    source =
                        read(&package_root.join("src").join(path)).map_err(BuiltinError::Read)?;
                }
                let source = source.ok_or(BuiltinError::MissingInput)?;
                text.push_str(&source);
            } else {
                text.push_str(&value);
            }
        }
        text.as_deref()
            .and_then(Self::parse)
            .ok_or(BuiltinError::Unsupported)
    }

    /// Parse the grammar and validate its rule names and references. The parse tree contains
    /// the names and docs needed to describe the Rust enum.
    fn parse(text: &str) -> Option<Self> {
        let pairs = parser::parse(Rule::grammar_rules, text).ok()?;
        let builtins = validator::validate_pairs(pairs.clone()).ok()?;

        let mut docs = Vec::new();
        let mut rule_docs = Vec::new();
        let mut rules = Vec::new();
        for pair in pairs {
            let kind = pair.as_rule();
            let Some(inner) = pair.into_inner().next() else {
                continue;
            };
            match (kind, inner.as_rule()) {
                (Rule::grammar_doc, Rule::inner_doc) => docs.push(inner.as_str()),
                (Rule::grammar_rule, Rule::line_doc) => {
                    rule_docs.extend(inner.into_inner().map(|line| line.as_str()));
                }
                (Rule::grammar_rule, Rule::identifier) => {
                    rules.push(GrammarRule {
                        name: inner.as_str().to_owned(),
                        docs: rule_docs.join("\n"),
                    });
                    rule_docs.clear();
                }
                _ => {}
            }
        }
        Some(Self {
            docs: docs.join("\n"),
            rules,
            uses_eoi: builtins.contains(&"EOI"),
        })
    }
}
