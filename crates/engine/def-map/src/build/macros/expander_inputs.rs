//! Interpret reads in an item or member list. Name lookup happens later in the
//! caller's module. Keep each written token even if the template omits it.

use rg_ir_model::{FileId, LocalDefRef, ModuleRef, Path, Span};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax};
use rg_proc_macro_expander::{
    ExpanderInputRead, ExpanderInputReadKind, ExpanderNote, ExpanderOutput, ExpanderResult,
};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasGenericArgs as _},
};
use rg_text::Name;
use rg_tt::{
    Span as TtSpan, TopSubtree,
    tt::{Leaf, LitKind},
};

use crate::{
    ExpanderInputNote, ExpanderRead, ExpanderReadTarget,
    macro_copies::{ForwardedMacroInputs, expansion_argument_origin},
    source::expander_read::{ExpanderInputSources, ExpanderOrigin},
};

/// Written references and help from one or more rules on the same item.
#[derive(Default)]
pub(super) struct ItemMacroInputs {
    pub(super) reads: Vec<ExpanderRead<ExpanderOrigin>>,
    pub(super) notes: Vec<ExpanderInputNote<ExpanderOrigin>>,
}

impl ItemMacroInputs {
    /// For a bang call, generated declarations and uses of the arguments are independent.
    /// Even `observe!(Row)` with an `unknown` result can have a `ty(Row)` read.
    pub(super) fn from_bang(
        expansion: ExpanderOutput,
        module: ModuleRef,
        site: TtSpan,
        forwarding: Option<&ForwardedMacroInputs>,
        definition: LocalDefRef,
    ) -> (Option<ExpansionSyntax>, Self) {
        let expansion = expansion.parse(ExpansionParseKind::Items);
        let resolver = InputReadResolver {
            module,
            file: FileId::from_raw(site.anchor.file_id.raw_file_id()),
            input_token: &|token| expansion_argument_origin(site, token, forwarding),
        };
        let mut inputs = Self::default();
        resolver.record_notes(definition, expansion.notes, &mut inputs);
        for role in expansion.reads {
            resolver.record_read(role, &mut inputs);
        }
        let syntax = match expansion.output {
            Some(ExpanderResult::Rust(syntax)) => Some(syntax),
            Some(ExpanderResult::Unknown | ExpanderResult::Opaque(_)) | None => None,
        };
        (syntax, inputs)
    }

    pub(super) fn record_into(self, store: &mut ExpanderInputSources) {
        store.record_reads(self.reads);
        store.record_notes(self.notes);
    }
}

/// The same path can come from an annotated item or from an argument forwarded
/// through another macro. Each caller knows how to recover the original token.
pub(super) struct InputReadResolver<'a> {
    pub(super) module: ModuleRef,
    pub(super) file: FileId,
    pub(super) input_token: &'a dyn Fn(TtSpan) -> Option<TtSpan>,
}

impl InputReadResolver<'_> {
    pub(super) fn record_notes(
        &self,
        definition: LocalDefRef,
        notes: Vec<ExpanderNote>,
        inputs: &mut ItemMacroInputs,
    ) {
        for note in notes {
            if let Some(token) = (self.input_token)(note.token) {
                inputs.notes.push(ExpanderInputNote::new(
                    self.module,
                    self.file,
                    ExpanderOrigin::Token(token),
                    definition,
                    note,
                ));
            }
        }
    }

    pub(super) fn record_read(&self, role: ExpanderInputRead, inputs: &mut ItemMacroInputs) {
        let reads = &mut inputs.reads;
        match role.kind {
            // Only an attribute with a written function can resolve this read.
            ExpanderInputReadKind::Parameter => {}
            ExpanderInputReadKind::Expr => {
                self.syntax_paths(&role.tokens, ExpansionParseKind::Expr, reads)
            }
            ExpanderInputReadKind::Type => {
                self.syntax_paths(&role.tokens, ExpansionParseKind::Type, reads)
            }
            ExpanderInputReadKind::ModulePath => {
                self.string_path(&role.tokens, ExpanderReadTarget::Module, reads)
            }
            ExpanderInputReadKind::TypePath => {
                self.string_path(&role.tokens, ExpanderReadTarget::Type, reads)
            }
            ExpanderInputReadKind::ValuePath => {
                self.string_path(&role.tokens, ExpanderReadTarget::Value, reads)
            }
        }
    }

    pub(super) fn read(
        &self,
        span: ExpanderOrigin,
        target: ExpanderReadTarget<ExpanderOrigin>,
    ) -> ExpanderRead<ExpanderOrigin> {
        ExpanderRead {
            file: self.file,
            module: self.module.module,
            span,
            target,
        }
    }

    /// For `#[serde(with = "crate::codec")]`, record each segment at its position inside
    /// the quotes. The rule chooses the final segment's namespace.
    fn string_path(
        &self,
        tokens: &TopSubtree,
        target: fn(Path) -> ExpanderReadTarget<ExpanderOrigin>,
        reads: &mut Vec<ExpanderRead<ExpanderOrigin>>,
    ) {
        let Ok(Leaf::Literal(literal)) = tokens.iter().expect_literal() else {
            return;
        };
        let Some(origin) = (self.input_token)(literal.span) else {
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
            // In a value path like `crate::Row::new`, the prefix can name a module
            // or a type. Only the last segment names a value.
            let target = match target(prefix) {
                ExpanderReadTarget::Value(path) if names.peek().is_some() => {
                    ExpanderReadTarget::Type(path)
                }
                target => target,
            };
            reads.push(self.read(span, target));
        }
    }

    /// Item reads can resolve module paths. Skip paths inside a closure,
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
            let Some(span) = (self.input_token)(origin) else {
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
            // Prefixes such as `Policies` in `Policies::choose` can be types or modules.
            // In `Row { value: 1 }`, the record name also lives in the type namespace.
            let target = if path.syntax().parent().is_some_and(|parent| {
                ast::Path::can_cast(parent.kind())
                    || ast::PathType::can_cast(parent.kind())
                    || ast::RecordExpr::can_cast(parent.kind())
            }) {
                ExpanderReadTarget::Type(written)
            } else {
                ExpanderReadTarget::Value(written)
            };
            reads.push(self.read(ExpanderOrigin::Token(span), target));
        }
    }
}
