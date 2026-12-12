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
            .filter_map(|role| Self::read_tokens(role, site))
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

    /// Retry the match with a temporary name after one unfinished dot. If an
    /// expression read captured that name, return the original expression with its
    /// dot so the editor can offer members. The retry supplies only those reads.
    pub(crate) fn recover_member(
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
        let hole = MemberHole::new(site);
        let Some(repaired) = hole.insert(input)? else {
            return Ok(Vec::new());
        };
        let Some(expanded) = expander.expand(ExpanderInput::Function(&repaired), site, cfg)? else {
            return Ok(Vec::new());
        };
        let mut reads = Vec::new();
        for role in expanded
            .reads
            .into_iter()
            .filter(|role| role.kind == ExpanderInputReadKind::Expr)
        {
            if let Some(original) = hole.remove(&role.tokens)?
                && let Some(repaired) =
                    ExpansionOrigin::ProcExpander.parse(role.tokens, ExpansionParseKind::Expr)
                && repaired.parse.parse_errors().is_empty()
                && let Some(syntax) =
                    ExpansionOrigin::ProcExpander.parse(original, ExpansionParseKind::Expr)
            {
                reads.push(syntax);
            }
        }
        Ok(reads)
    }

    fn read_tokens(role: ExpanderInputRead, site: Span) -> Option<TopSubtree> {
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
                tree.extend_with_tt(role.tokens.view().token_trees());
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

/// A temporary identifier for the missing member in `user.`. Its synthetic span
/// lets us recognize it in a capture even if the caller used the same spelling.
struct MemberHole {
    marker: Ident,
}

impl MemberHole {
    fn new(mut site: Span) -> Self {
        site.origins = TokenOrigins::synthetic(u32::MAX);
        Self {
            marker: Ident::new("__rg_unfinished_member", site),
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
            hole: &MemberHole,
            mut input: TtIter<'_>,
            depth: usize,
            out: &mut TopSubtreeBuilder,
            count: &mut usize,
            inserting: bool,
        ) -> Result<()> {
            anyhow::ensure!(depth <= MAX_DEPTH, ExpansionLimit::Input);
            let mut follows_dot = false;
            while let Some(token) = input.next() {
                match token {
                    TtElement::Leaf(Leaf::Ident(name)) if !inserting && name == hole.marker => {
                        *count += 1;
                    }
                    TtElement::Leaf(leaf) => {
                        let dot = matches!(&leaf, Leaf::Punct(p) if p.char == '.');
                        out.push(leaf);
                        if inserting
                            && dot
                            && !follows_dot
                            && matches!(
                                input.peek(),
                                None | Some(TtElement::Leaf(Leaf::Punct(Punct { char: ',', .. })))
                            )
                        {
                            out.push(Leaf::Ident(hole.marker.clone()));
                            *count += 1;
                        }
                        follows_dot = dot;
                    }
                    TtElement::Subtree(subtree, children) => {
                        out.open(subtree.delimiter.kind, subtree.delimiter.open);
                        visit(hole, children, depth + 1, out, count, inserting)?;
                        out.close(subtree.delimiter.close);
                        follows_dot = false;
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
