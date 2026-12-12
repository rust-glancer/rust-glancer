//! The `reads` clause describes what a macro does with its input. By the time we
//! read the clause here, its captures have been filled in. For example, matching
//! `skip(request)` can turn `parameter($p)` into `parameter(request)`.

use anyhow::{Context as _, Result};
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax};
use rg_syntax::{AstNode as _, ast, utils::normalized_syntax_text};
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, DelimiterKind, TtElement, iter::TtIter},
};

use crate::{ExpanderDescriptionId, descriptions::DescriptionNames};

/// The references and editor notes described by one expanded `reads` clause.
#[derive(Default)]
pub(crate) struct ParsedReads {
    pub(crate) roles: Vec<ExpanderInputRead>,
    pub(crate) notes: Vec<ExpanderNote>,
}

impl ParsedReads {
    /// Read the clause after the rule substitutes its captures. Notes keep the
    /// span of their input token and the ID of their description in the bundle.
    pub(crate) fn parse(tokens: &TopSubtree, description_names: &DescriptionNames) -> Result<Self> {
        let mut input = tokens.iter();
        let mut reads = Self::default();
        while !input.is_empty() {
            let name = input.expect_ident().ok().context("expected input role")?;
            let (group, args) = input
                .expect_subtree()
                .ok()
                .context("expected role arguments")?;
            anyhow::ensure!(
                group.delimiter.kind == DelimiterKind::Parenthesis,
                "expected role arguments in parentheses"
            );
            input
                .expect_char(';')
                .ok()
                .context("expected ';' after role")?;
            let site = group.delimiter.open;
            if name.sym.as_str() == "note" {
                reads
                    .notes
                    .push(ExpanderNote::parse(args, site, description_names)?);
            } else {
                reads
                    .roles
                    .push(ExpanderInputRead::parse(name.sym.as_str(), args, site)?);
            }
        }
        Ok(reads)
    }
}

/// How analysis should interpret the captured tokens. For example, `ty(Vec<T>)`
/// carries an ordinary Rust type. In `path_in_string("crate::Row", type)` the
/// tokens come from a string literal and `type` tells us how to look up `Row`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpanderInputReadKind {
    Parameter,
    Expr,
    Type,
    ModulePath,
    TypePath,
    ValuePath,
    /// Predicates following a Rust `where`, e.g. `"Item: Clone, T: Into<Row>"`.
    WherePredicates,
}

/// A fragment of macro input together with its meaning in Rust. For example,
/// `expr($value)` can carry the tokens of `request.uri` back to body lowering,
/// where the caller's local variable `request` is in scope.
#[derive(Debug)]
pub struct ExpanderInputRead {
    pub kind: ExpanderInputReadKind,
    pub tokens: TopSubtree,
}

impl ExpanderInputRead {
    fn parse(name: &str, mut args: TtIter<'_>, site: Span) -> Result<Self> {
        let (kind, payload) = match name {
            "expr" => (ExpanderInputReadKind::Expr, args.remaining()),
            "ty" => (ExpanderInputReadKind::Type, args.remaining()),
            "parameter" => {
                let value = args.remaining();
                args.expect_ident()
                    .ok()
                    .context("expected a parameter name")?;
                anyhow::ensure!(args.is_empty(), "expected one parameter");
                (ExpanderInputReadKind::Parameter, value)
            }
            "where_in_string" => {
                let value = args.remaining();
                args.expect_literal()
                    .ok()
                    .context("expected a where predicates literal")?;
                anyhow::ensure!(args.is_empty(), "expected one literal");
                (ExpanderInputReadKind::WherePredicates, value)
            }
            "path_in_string" => {
                let start = args.savepoint();
                args.expect_literal()
                    .ok()
                    .context("expected a path literal")?;
                let value = args.from_savepoint(start);
                args.expect_comma()
                    .ok()
                    .context("expected a path namespace")?;
                let kind = match args
                    .expect_ident()
                    .ok()
                    .context("expected a namespace")?
                    .sym
                    .as_str()
                {
                    "module" => ExpanderInputReadKind::ModulePath,
                    "type" => ExpanderInputReadKind::TypePath,
                    "value" => ExpanderInputReadKind::ValuePath,
                    _ => anyhow::bail!("unknown string path namespace"),
                };
                anyhow::ensure!(args.is_empty(), "unexpected path role argument");
                (kind, value)
            }
            _ => anyhow::bail!("unknown input role {name}"),
        };
        Ok(Self {
            kind,
            tokens: TopSubtree::from_token_trees(Delimiter::invisible_spanned(site), payload),
        })
    }
}

/// Editor help attached to a single input token, such as `High` in `durability = High`.
/// The span identifies the occurrence to hover. The description ID selects its
/// Markdown from the bundle, and an optional Rust path supplies a navigation target.
#[derive(Debug)]
pub struct ExpanderNote {
    pub token: Span,
    pub description_id: ExpanderDescriptionId,
    pub target: Option<String>,
}

impl ExpanderNote {
    fn parse(
        mut args: TtIter<'_>,
        site: Span,
        description_names: &DescriptionNames,
    ) -> Result<Self> {
        let Some(TtElement::Leaf(token)) = args.next() else {
            anyhow::bail!("a note needs one input token")
        };
        args.expect_comma()
            .ok()
            .context("expected a description name")?;
        let id = args
            .expect_ident()
            .ok()
            .context("expected a description name")?;
        let description_id = description_names
            .iter_with_ids()
            .find_map(|(description_id, name)| (name == id.sym.as_str()).then_some(description_id))
            .with_context(|| format!("unknown description {id}"))?;
        let target = if args.is_empty() {
            None
        } else {
            args.expect_comma()
                .ok()
                .context("expected a Rust destination")?;
            let tree =
                TopSubtree::from_token_trees(Delimiter::invisible_spanned(site), args.remaining());
            let (parse, _) = ExpansionSyntax::parse_token_tree(&tree, ExpansionParseKind::Expr);
            let root = parse.syntax_node();
            let expr = ast::PathExpr::cast(root);
            let path = expr
                .and_then(|p| p.path())
                .context("expected a Rust destination path")?;
            anyhow::ensure!(parse.parse_errors().is_empty(), "invalid note destination");
            Some(normalized_syntax_text(&path))
        };
        Ok(Self {
            token: *token.span(),
            description_id,
            target,
        })
    }
}
