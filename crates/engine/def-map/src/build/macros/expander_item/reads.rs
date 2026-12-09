//! Resolve names that an expander recognized in its input. Each result keeps a written
//! span so hover and navigation can find the same token in the editor.

use anyhow::Result;
use rg_ir_model::{ModuleId, Path, Span};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax};
use rg_source::QueryContext;
use rg_syntax::{
    AstNode as _,
    ast::{self, HasGenericArgs as _, HasName as _},
};
use rg_text::Name;
use rg_tt::{
    TopSubtree,
    tt::{Leaf, LitKind},
};

use super::owner::OwnerSyntax;
use crate::{ExpanderRead, ExpanderReadTarget};

pub(super) struct InputReadResolver<'a, 'db> {
    pub(super) owner: &'a OwnerSyntax,
    pub(super) module: ModuleId,
    pub(super) db: &'a QueryContext<'db>,
}

impl InputReadResolver<'_, '_> {
    fn read(&self, span: Span, target: ExpanderReadTarget) -> ExpanderRead {
        ExpanderRead {
            file: self.owner.file,
            module: self.module,
            span,
            target,
        }
    }

    /// A parameter name can occur inside a destructuring pattern or be the receiver.
    /// Only record a destination when exactly one written binding matches.
    pub(super) fn parameter(&self, tokens: &TopSubtree) -> Result<Option<ExpanderRead>> {
        let ast::Item::Fn(function) = &self.owner.item else {
            return Ok(None);
        };
        let (Some(params), Ok(name)) = (function.param_list(), tokens.iter().expect_ident()) else {
            return Ok(None);
        };
        let Some(span) = self.owner.physical_token(name.span, self.db)? else {
            return Ok(None);
        };
        let bindings = params
            .params()
            .filter_map(|param| param.pat())
            .flat_map(|pat| pat.syntax().descendants())
            .filter_map(ast::IdentPat::cast)
            .filter_map(|pat| pat.name())
            .filter(|binding| binding.text().trim_start_matches("r#") == name.sym.as_str());
        let receiver = params
            .self_param()
            .and_then(|param| param.name())
            .filter(|_| name.sym.as_str() == "self");
        let mut candidates = bindings.chain(receiver);
        let (Some(binding), None) = (candidates.next(), candidates.next()) else {
            return Ok(None);
        };
        let declaration = self.owner.span(binding.syntax().text_range());
        Ok(self
            .owner
            .physical_token(declaration, self.db)?
            .map(|declaration| self.read(span, ExpanderReadTarget::Parameter { declaration })))
    }

    /// For `#[serde(with = "crate::codec")]`, record each segment at its position inside
    /// the quotes. A prefix names a module. The rule chooses the final segment's namespace.
    pub(super) fn string_path(
        &self,
        tokens: &TopSubtree,
        target: fn(Path) -> ExpanderReadTarget,
        reads: &mut Vec<ExpanderRead>,
    ) -> Result<()> {
        let Ok(Leaf::Literal(literal)) = tokens.iter().expect_literal() else {
            return Ok(());
        };
        let Some(range) = self.owner.physical_token(literal.span, self.db)? else {
            return Ok(());
        };
        let quote_len = match literal.kind {
            LitKind::Str => 1,
            LitKind::StrRaw(hashes) => 2 + u32::from(hashes),
            _ => return Ok(()),
        };
        if literal.suffix_len != 0
            || literal.text().contains('\\')
            || range.len() as usize != literal.to_string().len()
        {
            return Ok(());
        }

        let Ok(ast::Expr::PathExpr(expr)) =
            ast::Expr::parse(literal.text(), literal.span.ctx.edition()).ok()
        else {
            return Ok(());
        };
        let Some(path) = expr.path() else {
            return Ok(());
        };
        let names: Option<Vec<_>> = path
            .segments()
            .map(|segment| {
                if segment.generic_arg_list().is_some() {
                    return None;
                }
                segment.name_ref()
            })
            .collect();
        let Some(names) = names else { return Ok(()) };
        let mut names = names.into_iter().peekable();
        while let Some(name) = names.next() {
            let segment = name.syntax().text_range();
            let Some(prefix) = Path::from_text(&literal.text()[..usize::from(segment.end())], None)
            else {
                continue;
            };
            let span = Span {
                start: range.start + quote_len + u32::from(segment.start()),
                end: range.start + quote_len + u32::from(segment.end()),
            };
            let target = if names.peek().is_some() {
                ExpanderReadTarget::Module(prefix)
            } else {
                target(prefix)
            };
            reads.push(self.read(span, target));
        }
        Ok(())
    }

    /// Item-attribute reads can resolve module paths. Skip paths inside a closure,
    /// block or match arm where a local binding could hide an outer name.
    pub(super) fn syntax_paths(
        &self,
        tokens: &TopSubtree,
        kind: ExpansionParseKind,
        reads: &mut Vec<ExpanderRead>,
    ) -> Result<()> {
        let (parse, spans) = ExpansionSyntax::parse_token_tree(tokens, kind);
        if !parse.parse_errors().is_empty() {
            return Ok(());
        }
        for path in parse
            .syntax_node()
            .descendants()
            .filter_map(ast::Path::cast)
        {
            if path.syntax().ancestors().any(|node| {
                ast::ClosureExpr::can_cast(node.kind())
                    || ast::BlockExpr::can_cast(node.kind())
                    || ast::MatchArm::can_cast(node.kind())
            }) {
                continue;
            }
            let Some(name) = path.segment().and_then(|s| s.name_ref()) else {
                continue;
            };
            let Some(origin) = spans.span_for_range(name.syntax().text_range()) else {
                continue;
            };
            let Some(span) = self.owner.physical_token(origin, self.db)? else {
                continue;
            };
            let absolute = path
                .first_segment()
                .is_some_and(|s| s.coloncolon_token().is_some());
            let names = path
                .segments()
                .map(|s| {
                    s.name_ref()
                        .map(|n| Name::new(n.text().trim_start_matches("r#")))
                })
                .collect::<Option<Vec<_>>>();
            let Some(written) =
                names.and_then(|names| Path::from_syntax_names(absolute, names, None))
            else {
                continue;
            };
            // A qualifier can name either a module or a type, as in `policy::choose`
            // and `Policies::choose`.
            let target = if path.syntax().parent().is_some_and(|parent| {
                ast::Path::can_cast(parent.kind()) || ast::PathType::can_cast(parent.kind())
            }) {
                ExpanderReadTarget::Type(written)
            } else {
                ExpanderReadTarget::Value(written)
            };
            reads.push(self.read(span, target));
        }
        Ok(())
    }
}
