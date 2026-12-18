//! The `reads` clause describes what a macro does with its input. By the time we
//! read the clause here, its captures have been filled in. For example, matching
//! `skip(request)` can turn `parameter($p)` into `parameter(request)`.

use anyhow::{Context as _, Result};
use proc_macro2::{TokenStream, TokenTree};
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax};
use rg_syntax::{AstNode as _, ast, utils::normalized_syntax_text};
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, DelimiterKind, TtElement, iter::TtIter},
};

use crate::{ExpanderDescriptionId, descriptions::DescriptionNames, expander::Invocation};

/// The same statement names are accepted in a literal `reads` clause and
/// in a statement assembled from several substitutions.
#[derive(Clone, Copy)]
enum Statement {
    Expr,
    Type,
    Parameter,
    WhereInString,
    PathInString,
    Note,
}

impl Statement {
    fn parse(name: &str) -> Result<Self> {
        Ok(match name {
            "expr" => Self::Expr,
            "ty" => Self::Type,
            "parameter" => Self::Parameter,
            "where_in_string" => Self::WhereInString,
            "path_in_string" => Self::PathInString,
            "note" => Self::Note,
            _ => anyhow::bail!("unknown input role {name}"),
        })
    }

    fn namespace(name: &str) -> Result<ExpanderInputReadKind> {
        Ok(match name {
            "module" => ExpanderInputReadKind::ModulePath,
            "type" => ExpanderInputReadKind::TypePath,
            "value" => ExpanderInputReadKind::ValuePath,
            _ => anyhow::bail!("unknown string path namespace {name}"),
        })
    }

    fn description(name: &str, descriptions: &DescriptionNames) -> Result<ExpanderDescriptionId> {
        descriptions
            .iter_with_ids()
            .find_map(|(id, declared)| (declared == name).then_some(id))
            .with_context(|| format!("unknown description {name}"))
    }
}

/// The references and editor notes described by one expanded `reads` clause.
#[derive(Default)]
pub(crate) struct ParsedReads {
    pub(crate) roles: Vec<ExpanderInputRead>,
    pub(crate) notes: Vec<ExpanderNote>,
}

impl ParsedReads {
    /// Literal reads can use the same parser as expanded reads. A template
    /// like `note($field, help)` still lets us check the name `help` even
    /// though only the invocation tells us what `$field` expands to.
    pub(crate) fn check(
        name: &str,
        args: TokenStream,
        descriptions: &DescriptionNames,
        site: Span,
    ) -> Result<()> {
        fn has_substitution(token: TokenTree) -> bool {
            match token {
                TokenTree::Punct(p) => p.as_char() == '$',
                TokenTree::Group(group) => group.stream().into_iter().any(has_substitution),
                _ => false,
            }
        }

        let statement = Statement::parse(name)?;
        anyhow::ensure!(!args.is_empty(), "expected an argument for {name}");
        if !args.clone().into_iter().any(has_substitution) {
            anyhow::ensure!(
                !matches!(statement, Statement::Note),
                "a note needs one input token"
            );
            let tree = crate::tokens::token_tree(args, site)?;
            return ExpanderInputRead::parse(statement, tree.iter(), site)?.check_syntax();
        }

        // Only these two statements refer to a name in the second argument.
        // Leave the rest of a computed statement to the expansion parser.
        if !matches!(statement, Statement::Note | Statement::PathInString) {
            return Ok(());
        }
        let tokens = args.into_iter().collect::<Vec<_>>();
        let second = tokens
            .split(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ','))
            .nth(1)
            .unwrap_or_default();
        match (statement, second) {
            (Statement::Note, [TokenTree::Ident(id)]) => {
                Statement::description(&id.to_string(), descriptions)?;
            }
            (Statement::PathInString, [TokenTree::Ident(id)]) => {
                Statement::namespace(&id.to_string())?;
            }
            (_, tokens) if tokens.iter().cloned().any(has_substitution) => {}
            (Statement::Note, _) => anyhow::bail!("expected a description name"),
            _ => anyhow::bail!("expected a path namespace"),
        }
        Ok(())
    }

    /// Read the clause after the rule substitutes its captures. Notes keep the
    /// span of their input token and the ID of their description in the bundle.
    pub(crate) fn parse(
        tokens: &TopSubtree,
        description_names: &DescriptionNames,
        call: &Invocation<'_>,
    ) -> Result<Self> {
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
            let statement = Statement::parse(name.sym.as_str())?;
            if matches!(statement, Statement::Note) {
                reads
                    .notes
                    .push(ExpanderNote::parse(args, site, description_names, call)?);
            } else {
                reads
                    .roles
                    .push(ExpanderInputRead::parse(statement, args, site)?);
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
    pub(crate) fn check_syntax(&self) -> Result<()> {
        let (kind, name) = match self.kind {
            ExpanderInputReadKind::Expr => (ExpansionParseKind::Expr, "expr"),
            ExpanderInputReadKind::Type => (ExpansionParseKind::Type, "ty"),
            _ => return Ok(()),
        };
        let (parsed, _) = ExpansionSyntax::parse_token_tree(&self.tokens, kind);
        anyhow::ensure!(parsed.parse_errors().is_empty(), "invalid {name} argument");
        Ok(())
    }

    fn parse(statement: Statement, mut args: TtIter<'_>, site: Span) -> Result<Self> {
        let (kind, payload) = match statement {
            Statement::Expr => (ExpanderInputReadKind::Expr, args.remaining()),
            Statement::Type => (ExpanderInputReadKind::Type, args.remaining()),
            Statement::Parameter => {
                let value = args.remaining();
                args.expect_ident()
                    .ok()
                    .context("expected a parameter name")?;
                anyhow::ensure!(args.is_empty(), "expected one parameter");
                (ExpanderInputReadKind::Parameter, value)
            }
            Statement::WhereInString => {
                let value = args.remaining();
                args.expect_literal()
                    .ok()
                    .context("expected a where predicates literal")?;
                anyhow::ensure!(args.is_empty(), "expected one literal");
                (ExpanderInputReadKind::WherePredicates, value)
            }
            Statement::PathInString => {
                let start = args.savepoint();
                args.expect_literal()
                    .ok()
                    .context("expected a path literal")?;
                let value = args.from_savepoint(start);
                args.expect_comma()
                    .ok()
                    .context("expected a path namespace")?;
                let namespace = args.expect_ident().ok().context("expected a namespace")?;
                let kind = Statement::namespace(namespace.sym.as_str())?;
                anyhow::ensure!(args.is_empty(), "unexpected path role argument");
                (kind, value)
            }
            Statement::Note => unreachable!("note handled separately"),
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
        call: &Invocation<'_>,
    ) -> Result<Self> {
        let Some(TtElement::Leaf(token)) = args.next() else {
            anyhow::bail!("a note needs one input token")
        };
        anyhow::ensure!(call.copied(&token)?, "a note needs a copied input token");
        args.expect_comma()
            .ok()
            .context("expected a description name")?;
        let id = args
            .expect_ident()
            .ok()
            .context("expected a description name")?;
        let description_id = Statement::description(id.sym.as_str(), description_names)?;
        let target = if args.is_empty() {
            None
        } else {
            args.expect_comma()
                .ok()
                .context("expected a Rust destination")?;
            let tree =
                TopSubtree::from_token_trees(Delimiter::invisible_spanned(site), args.remaining());
            Some(Self::destination(&tree)?)
        };
        Ok(Self {
            token: *token.span(),
            description_id,
            target,
        })
    }

    fn destination(tree: &TopSubtree) -> Result<String> {
        let (parse, _) = ExpansionSyntax::parse_token_tree(tree, ExpansionParseKind::Expr);
        let path = ast::PathExpr::cast(parse.syntax_node())
            .and_then(|p| p.path())
            .context("expected a Rust destination path")?;
        anyhow::ensure!(parse.parse_errors().is_empty(), "invalid note destination");
        Ok(normalized_syntax_text(&path))
    }
}
