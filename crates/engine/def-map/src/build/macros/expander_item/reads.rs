//! Interpret each rule's reads and notes in the scope of the written item. Each result
//! keeps the original token so hover and navigation can find the same token in the editor.

use rg_ir_model::{DefMapRef, ModuleId, ModuleRef, Path, Span};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax};
use rg_proc_macro_expander::{ExpanderInputRead, ExpanderInputReadKind, ExpanderNote};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasGenericArgs as _, HasName as _},
};
use rg_text::Name;
use rg_tt::{
    TopSubtree,
    tt::{Leaf, LitKind},
};

use super::{calls::ResolvedCall, owner::OwnerSyntax};
use crate::{
    ExpanderInputNote, ExpanderRead, ExpanderReadTarget,
    source::expander_read::{ExpanderBodyExpression, ExpanderOrigin},
};

/// Information for editor queries about written input tokens. The rule can describe a use
/// here even when that token disappears from the expansion.
#[derive(Default)]
pub(super) struct ItemInputSources {
    pub(super) reads: Vec<ExpanderRead<ExpanderOrigin>>,
    pub(super) notes: Vec<ExpanderInputNote<ExpanderOrigin>>,
    pub(super) expressions: Vec<ExpanderBodyExpression>,
}

impl ItemInputSources {
    /// Record module-scope reads now and keep expression tokens that need the written body.
    /// For example, `#[input(initialize = Input::load)]` can resolve in the module, while
    /// `#[instrument(fields(user = request.user))]` needs the function's parameters.
    pub(super) fn record_expansion(
        &mut self,
        owner: &OwnerSyntax,
        module: ModuleRef,
        call: &ResolvedCall<'_>,
        forwards_owner: bool,
        notes: Vec<ExpanderNote>,
        roles: Vec<ExpanderInputRead>,
    ) {
        for note in notes {
            if let Some(token) = owner.input_token(note.token) {
                self.notes.push(ExpanderInputNote::new(
                    module,
                    owner.file,
                    ExpanderOrigin::Token(token),
                    call.definition.def_ref,
                    note,
                ));
            }
        }

        let resolver = InputReadResolver {
            owner,
            module: module.module,
        };
        let forwards_function = forwards_owner && matches!(owner.item, ast::Item::Fn(_));
        let body_expression = |tokens: TopSubtree| ExpanderBodyExpression {
            tokens: tokens.into(),
            site: call.site,
            defining_crate: call.definition.data.dollar_crate,
        };
        for role in roles {
            match role.kind {
                ExpanderInputReadKind::Parameter => {
                    let Some(read) = resolver.parameter(&role.tokens) else {
                        continue;
                    };
                    // In `skip(request)`, verify that `request` names a written parameter first.
                    // A block-local function's parameters can only be found through its body.
                    if forwards_function && matches!(module.origin, DefMapRef::Body(_)) {
                        self.expressions.push(body_expression(role.tokens));
                    } else {
                        self.reads.push(read);
                    }
                }
                ExpanderInputReadKind::Expr if forwards_function => {
                    self.expressions.push(body_expression(role.tokens))
                }
                ExpanderInputReadKind::Expr => {
                    resolver.syntax_paths(&role.tokens, ExpansionParseKind::Expr, &mut self.reads)
                }
                ExpanderInputReadKind::Type => {
                    resolver.syntax_paths(&role.tokens, ExpansionParseKind::Type, &mut self.reads)
                }
                ExpanderInputReadKind::ModulePath => {
                    resolver.string_path(&role.tokens, ExpanderReadTarget::Module, &mut self.reads)
                }
                ExpanderInputReadKind::TypePath => {
                    resolver.string_path(&role.tokens, ExpanderReadTarget::Type, &mut self.reads)
                }
                ExpanderInputReadKind::ValuePath => {
                    resolver.string_path(&role.tokens, ExpanderReadTarget::Value, &mut self.reads)
                }
            }
        }
    }
}

struct InputReadResolver<'a> {
    owner: &'a OwnerSyntax,
    module: ModuleId,
}

impl InputReadResolver<'_> {
    fn read(
        &self,
        span: ExpanderOrigin,
        target: ExpanderReadTarget<ExpanderOrigin>,
    ) -> ExpanderRead<ExpanderOrigin> {
        ExpanderRead {
            file: self.owner.file,
            module: self.module,
            span,
            target,
        }
    }

    /// Link `skip(request)` to a written parameter, including a name inside `(request, _)`.
    /// `skip(self)` can link to the receiver. Only record a destination when exactly one
    /// written binding matches.
    fn parameter(&self, tokens: &TopSubtree) -> Option<ExpanderRead<ExpanderOrigin>> {
        let ast::Item::Fn(function) = &self.owner.item else {
            return None;
        };
        let (Some(params), Ok(name)) = (function.param_list(), tokens.iter().expect_ident()) else {
            return None;
        };
        let span = self.owner.input_token(name.span)?;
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
            return None;
        };
        let declaration = self.owner.span(binding.syntax().text_range());
        let declaration = ExpanderOrigin::Token(self.owner.input_token(declaration)?);
        Some(self.read(
            ExpanderOrigin::Token(span),
            ExpanderReadTarget::Parameter { declaration },
        ))
    }

    /// For `#[serde(with = "crate::codec")]`, record each segment at its position inside
    /// the quotes. A prefix names a module. The rule chooses the final segment's namespace.
    fn string_path(
        &self,
        tokens: &TopSubtree,
        target: fn(Path) -> ExpanderReadTarget<ExpanderOrigin>,
        reads: &mut Vec<ExpanderRead<ExpanderOrigin>>,
    ) {
        let Ok(Leaf::Literal(literal)) = tokens.iter().expect_literal() else {
            return;
        };
        let Some(origin) = self.owner.input_token(literal.span) else {
            return;
        };
        let quote_len = match literal.kind {
            LitKind::Str => 1,
            LitKind::StrRaw(hashes) => 2 + u32::from(hashes),
            _ => return,
        };
        // The parsed path's byte offsets must line up with the text inside the quotes.
        // An escape such as `\x63` would require a map from the decoded path back to the file.
        if literal.suffix_len != 0 || literal.text().contains('\\') {
            return;
        }

        let length = literal.to_string().len() as u32;
        let Ok(ast::Expr::PathExpr(expr)) =
            ast::Expr::parse(literal.text(), literal.span.ctx.edition()).ok()
        else {
            return;
        };
        let Some(path) = expr.path() else {
            return;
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
        let Some(names) = names else { return };
        let mut names = names.into_iter().peekable();
        while let Some(name) = names.next() {
            let segment = name.syntax().text_range();
            let Some(prefix) = Path::from_text(&literal.text()[..usize::from(segment.end())], None)
            else {
                continue;
            };
            let span = ExpanderOrigin::StringSegment {
                literal: origin,
                length,
                segment: Span {
                    start: quote_len + u32::from(segment.start()),
                    end: quote_len + u32::from(segment.end()),
                },
            };
            let target = if names.peek().is_some() {
                ExpanderReadTarget::Module(prefix)
            } else {
                target(prefix)
            };
            reads.push(self.read(span, target));
        }
    }

    /// Item-attribute reads can resolve module paths. Skip paths inside a closure,
    /// block or match arm where a local binding could hide an outer name.
    fn syntax_paths(
        &self,
        tokens: &TopSubtree,
        kind: ExpansionParseKind,
        reads: &mut Vec<ExpanderRead<ExpanderOrigin>>,
    ) {
        let (parse, spans) = ExpansionSyntax::parse_token_tree(tokens, kind);
        if !parse.parse_errors().is_empty() {
            return;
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
            let Some(span) = self.owner.input_token(origin) else {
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
            // For `Policies::choose`, look up the prefix in the type namespace, which also
            // contains modules. Look up the final segment as a value.
            let target = if path.syntax().parent().is_some_and(|parent| {
                ast::Path::can_cast(parent.kind()) || ast::PathType::can_cast(parent.kind())
            }) {
                ExpanderReadTarget::Type(written)
            } else {
                ExpanderReadTarget::Value(written)
            };
            reads.push(self.read(ExpanderOrigin::Token(span), target));
        }
    }
}
