//! Turning the result of a function-like expander into syntax that body lowering
//! can analyze. It parses a Rust template in the call's position and parses
//! `opaque(Row)` as the type `Row`. An `expr(...)` or `ty(...)` read is analyzed
//! alongside the result using the caller's locals and imports.

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_macro_expand::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax,
    expander_limits::{ExpansionLimit, MAX_DEPTH, within_limits},
};
use rg_tt::{
    Span, TokenOrigins, TopSubtree,
    tt::{
        Delimiter, DelimiterKind, Ident, Leaf, Punct, Spacing, TopSubtreeBuilder, TtElement,
        iter::TtIter,
    },
};

use crate::{
    ExpanderFailure, ExpanderInput, ExpanderInputRead, ExpanderInputReadKind, ExpanderNote,
    ExpanderOutput, ExpanderResult, ProcExpander,
};

/// For a call such as `query!("...", user.id)`, body lowering can use the result
/// type from `output` and still give `user.id` navigation through `reads`.
pub struct ExpanderBodySyntax {
    pub output: Result<ExpanderResult<ExpansionSyntax>, ExpanderFailure>,
    pub reads: Vec<ExpansionSyntax>,
    pub notes: Vec<ExpanderNote>,
}

impl ExpanderBodySyntax {
    pub(crate) fn from_expansion(
        expanded: ExpanderOutput,
        site: Span,
        position: ExpansionParseKind,
    ) -> Self {
        let expanded = expanded.parse(position);
        let mut output = expanded.output;
        let mut reads = Vec::new();
        // A bad result must not hide a valid read. For example, the editor
        // can still resolve an argument of a call used in the wrong position.
        for tokens in expanded
            .reads
            .into_iter()
            .filter_map(|role| Self::read_tokens(role, site, false))
        {
            if let Some(syntax) =
                ExpansionOrigin::ProcExpander.parse(tokens, ExpansionParseKind::Expr)
                && syntax.parse.parse_errors().is_empty()
            {
                reads.push(syntax);
            } else if output.is_ok() {
                output = Err(ExpanderFailure::Reads);
            }
        }
        Self {
            output,
            reads,
            notes: expanded.notes,
        }
    }

    /// Retry a call such as `uri!(show(settings::))` with a temporary name.
    /// Only keep reads that captured it. Remove it again before lowering so
    /// completion sees the caller's unfinished path or member access.
    pub(crate) fn recover_reads(
        expander: &ProcExpander,
        input: &TopSubtree,
        site: Span,
        cfg: Option<CfgEvaluator<'_>>,
        position: ExpansionParseKind,
    ) -> Result<Vec<ExpansionSyntax>> {
        if !matches!(
            position,
            ExpansionParseKind::Expr | ExpansionParseKind::Statements
        ) || !within_limits(input)
        {
            return Ok(Vec::new());
        }
        let hole = MissingName::new(site);
        let Some(repaired) = hole.insert(input)? else {
            return Ok(Vec::new());
        };
        let Some(expanded) = expander.expand(ExpanderInput::Function(&repaired), site, cfg)? else {
            return Ok(Vec::new());
        };
        let mut reads = Vec::new();
        for mut role in expanded.reads {
            let Some(original) = hole.remove(&role.tokens)? else {
                continue;
            };
            // The missing name should be the only syntax error in this read.
            if role.check_syntax().is_err() {
                continue;
            }
            role.tokens = original;
            if let Some(tokens) = Self::read_tokens(role, site, true)
                && let Some(syntax) =
                    ExpansionOrigin::ProcExpander.parse(tokens, ExpansionParseKind::Expr)
            {
                reads.push(syntax);
            }
        }
        Ok(reads)
    }

    fn read_tokens(role: ExpanderInputRead, site: Span, recovering: bool) -> Option<TopSubtree> {
        Some(match role.kind {
            ExpanderInputReadKind::Expr => role.tokens,
            ExpanderInputReadKind::Type => {
                // Body lowering accepts expressions. For a type read such as `ty(Row)`,
                // build `{ let _: Row; }` so the usual type lookup sees the caller's imports.
                // The captured type keeps its source positions.
                let mut tree = TopSubtreeBuilder::new(Delimiter::invisible_spanned(site));
                let punct = |char| {
                    Leaf::Punct(Punct {
                        char,
                        spacing: Spacing::Alone,
                        span: site,
                    })
                };
                tree.open(DelimiterKind::Brace, site);
                tree.push(Leaf::Ident(Ident::new("let", site)));
                tree.push(Leaf::Ident(Ident::new("_", site)));
                tree.push(punct(':'));
                let ty = role.tokens.view().token_trees();
                if recovering {
                    // The parser stops at `)` in `(model::)`, but would consume
                    // the semicolon in `model::;` as part of the path.
                    tree.open(DelimiterKind::Parenthesis, site);
                    tree.extend_with_tt(ty);
                    tree.close(site);
                } else {
                    tree.extend_with_tt(ty);
                }
                tree.push(punct(';'));
                tree.close(site);
                tree.build()
            }
            // These reads require a declaration or a path inside a literal. Neither
            // has a body expression to lower.
            ExpanderInputReadKind::Parameter
            | ExpanderInputReadKind::WherePredicates
            | ExpanderInputReadKind::ModulePath
            | ExpanderInputReadKind::TypePath
            | ExpanderInputReadKind::ValuePath => return None,
        })
    }
}

/// A temporary identifier for `user.` or `settings::`. Its synthetic span
/// lets us recognize it in a capture even if the caller used the same spelling.
struct MissingName {
    marker: Ident,
}

impl MissingName {
    fn new(mut site: Span) -> Self {
        site.origins = TokenOrigins::synthetic(u32::MAX);
        Self {
            marker: Ident::new("__rg_unfinished_name", site),
        }
    }

    fn insert(&self, input: &TopSubtree) -> Result<Option<TopSubtree>> {
        self.rewrite(input, true)
    }

    fn remove(&self, input: &TopSubtree) -> Result<Option<TopSubtree>> {
        self.rewrite(input, false)
    }

    fn rewrite(&self, input: &TopSubtree, inserting: bool) -> Result<Option<TopSubtree>> {
        fn visit(
            hole: &MissingName,
            mut input: TtIter<'_>,
            depth: usize,
            out: &mut TopSubtreeBuilder,
            count: &mut usize,
            inserting: bool,
        ) -> Result<()> {
            anyhow::ensure!(depth <= MAX_DEPTH, ExpansionLimit::Input);
            let mut previous_joint = None;
            while let Some(token) = input.next() {
                match token {
                    TtElement::Leaf(Leaf::Ident(name)) if !inserting && name == hole.marker => {
                        *count += 1;
                    }
                    TtElement::Leaf(Leaf::Punct(p)) => {
                        // A range ends in `..`, and a single `:` can introduce a type.
                        let needs_name = match p.char {
                            '.' => previous_joint != Some('.'),
                            ':' => previous_joint == Some(':'),
                            _ => false,
                        };
                        // In `Vec<config::>` the closing `>` is punctuation,
                        // so the iterator still has a token after the path.
                        let at_end = match input.peek() {
                            None => true,
                            Some(TtElement::Leaf(Leaf::Punct(next))) => {
                                next.char == ',' || (p.char == ':' && next.char == '>')
                            }
                            _ => false,
                        };
                        previous_joint = (p.spacing == Spacing::Joint).then_some(p.char);
                        out.push(Leaf::Punct(p));
                        if inserting && needs_name && at_end {
                            out.push(Leaf::Ident(hole.marker.clone()));
                            *count += 1;
                        }
                    }
                    TtElement::Leaf(leaf) => {
                        out.push(leaf);
                        previous_joint = None;
                    }
                    TtElement::Subtree(subtree, children) => {
                        out.open(subtree.delimiter.kind, subtree.delimiter.open);
                        visit(hole, children, depth + 1, out, count, inserting)?;
                        out.close(subtree.delimiter.close);
                        previous_joint = None;
                    }
                }
            }
            Ok(())
        }
        let mut out = TopSubtreeBuilder::new(input.top_subtree().delimiter);
        let mut count = 0;
        visit(self, input.iter(), 0, &mut out, &mut count, inserting)?;
        Ok((count == 1).then(|| out.build()))
    }
}
