//! Interpret reads in an item or member list. Name lookup happens later in the
//! caller's module. Keep each written token even if the template omits it.

use std::sync::Arc;

use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{FileId, LocalDefRef, ModuleRef, Path, Span};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax};
use rg_proc_macro_expander::{
    ExpanderInput, ExpanderInputRead, ExpanderInputReadKind, ExpanderNote, ProcExpander,
};
use rg_syntax::{
    AstNode as _, SourceFile, SyntaxNode, TextRange,
    ast::{self, HasName as _},
};
use rg_text::Name;
use rg_tt::{
    Span as TtSpan, TopSubtree,
    tt::{Leaf, LitKind},
};
use wincode::{SchemaRead, SchemaWrite};

use crate::{
    ExpanderInputNote, ExpanderRead, ExpanderReadTarget,
    expander::ExpanderCall,
    macro_copies::{ForwardedMacroInputs, expansion_argument_origin},
    source::expander_read::{ExpanderInputSources, ExpanderOrigin},
};

/// Written references and help from one or more rules on the same item.
#[derive(Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(super) struct ItemMacroInputs {
    pub(super) reads: Vec<ExpanderRead<ExpanderOrigin>>,
    pub(super) notes: Vec<ExpanderInputNote<ExpanderOrigin>>,
}

impl ItemMacroInputs {
    /// For a bang call, generated declarations and uses of the arguments are independent.
    /// Even `observe!(Row)` with an `unknown` result can have a `ty(Row)` read.
    pub(super) fn from_bang(
        call: ExpanderCall<'_>,
        compiled: Option<Arc<ProcExpander>>,
        args: &TopSubtree,
        cfg: CfgEvaluator<'_>,
        forwarding: Option<&ForwardedMacroInputs>,
        definition: LocalDefRef,
    ) -> ajika::Result<(Option<ExpansionSyntax>, Self)> {
        let Some(expansion) = call.expand_items(compiled, ExpanderInput::Function(args), cfg)?
        else {
            return Ok((None, Self::default()));
        };
        let site = call.site;
        let resolver = InputReadResolver {
            module: call.module,
            file: FileId::from_raw(site.anchor.file_id.raw_file_id()),
            generics: None,
            derive_owner: None,
            input_token: &|token| expansion_argument_origin(site, token, forwarding),
        };
        let mut inputs = Self::default();
        resolver.record_notes(definition, expansion.notes, &mut inputs);
        for role in expansion.reads {
            resolver.record_read(role, &mut inputs);
        }
        Ok((expansion.output, inputs))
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
    pub(super) generics: Option<ast::GenericParamList>,
    pub(super) derive_owner: Option<&'a ast::Item>,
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
            ExpanderInputReadKind::Expr | ExpanderInputReadKind::Type => {
                let kind = if role.kind == ExpanderInputReadKind::Expr {
                    ExpansionParseKind::Expr
                } else {
                    ExpansionParseKind::Type
                };
                let (parse, spans) = ExpansionSyntax::parse_token_tree(&role.tokens, kind);
                if parse.parse_errors().is_empty() {
                    self.record_paths(&parse.syntax_node(), role.kind, reads, |range| {
                        let token = spans.span_for_range(range)?;
                        (self.input_token)(token).map(ExpanderOrigin::Token)
                    });
                }
            }
            ExpanderInputReadKind::ModulePath
            | ExpanderInputReadKind::TypePath
            | ExpanderInputReadKind::ValuePath
            | ExpanderInputReadKind::WherePredicates => self.string_paths(role, reads),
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

    /// A helper can contain a path, a type or a list of where predicates.
    /// Keep each name at its position inside the quotes, including nested types.
    fn string_paths(&self, role: ExpanderInputRead, reads: &mut Vec<ExpanderRead<ExpanderOrigin>>) {
        let Ok(Leaf::Literal(literal)) = role.tokens.iter().expect_literal() else {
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

        // Give the Rust parser a complete declaration for fragments such as
        // `"T: Into<Row>"`. The wrapper has no path of its own.
        let edition = literal.span.ctx.edition();
        let (root, prefix) = match role.kind {
            ExpanderInputReadKind::WherePredicates | ExpanderInputReadKind::TypePath => {
                let prefix = if role.kind == ExpanderInputReadKind::WherePredicates {
                    "struct Input where "
                } else {
                    "type Input = "
                };
                let text = format!("{prefix}{};", literal.text());
                let Ok(file) = SourceFile::parse(&text, edition).ok() else {
                    return;
                };
                (file.syntax().clone(), prefix.len() as u32)
            }
            _ => {
                let Ok(ast::Expr::PathExpr(expr)) = ast::Expr::parse(literal.text(), edition).ok()
                else {
                    return;
                };
                (expr.syntax().clone(), 0)
            }
        };
        let length = literal.to_string().len() as u32;
        self.record_paths(&root, role.kind, reads, |range| {
            let segment = Span {
                start: quote_len + u32::from(range.start()).checked_sub(prefix)?,
                end: quote_len + u32::from(range.end()).checked_sub(prefix)?,
            };
            Some(ExpanderOrigin::StringSegment {
                literal: origin,
                length,
                segment,
            })
        });
    }

    /// Item reads can resolve module paths. Skip paths inside a closure,
    /// block or match arm where a local binding could hide an outer name.
    fn record_paths(
        &self,
        syntax: &SyntaxNode,
        kind: ExpanderInputReadKind,
        reads: &mut Vec<ExpanderRead<ExpanderOrigin>>,
        origin: impl Fn(TextRange) -> Option<ExpanderOrigin>,
    ) {
        for path in syntax.descendants().filter_map(ast::Path::cast) {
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
            let Some(span) = origin(name.syntax().text_range()) else {
                continue;
            };
            let absolute = path
                .first_segment()
                .is_some_and(|s| s.coloncolon_token().is_some());
            let Some(mut names) = path
                .segments()
                .map(|s| {
                    s.name_ref()
                        .map(|n| Name::new(n.text().trim_start_matches("r#")))
                })
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            // In #[memsize(with = "Self::record")] the call happens inside the
            // generated impl. Use the derived type for lookup, but never record
            // the word Self as an occurrence to edit when renaming that type.
            if kind == ExpanderInputReadKind::ValuePath
                && !absolute
                && let Some(owner) = self.derive_owner
                && let [first, _, ..] = names.as_mut_slice()
                && first.as_str() == "Self"
            {
                let Some(ty) = ast::Adt::cast(owner.syntax().clone()).and_then(|adt| adt.name())
                else {
                    continue;
                };
                *first = Name::new(ty.text().trim_start_matches("r#"));
            }
            let Some(written) = Path::from_syntax_names(absolute, names, None) else {
                continue;
            };
            // In #[serde(bound = "T: Into<crate::T>")] on Wrapper<T>, only
            // crate::T can name a module item. The first T is a parameter.
            if written.root().is_relative()
                && let Some(first) = written.segments().first()
                && let Some(params) = &self.generics
                && params
                    .type_or_const_params()
                    .filter_map(|p| p.name())
                    .any(|name| name.text().trim_start_matches("r#") == first.as_str())
            {
                continue;
            }
            // Prefixes such as `Policies` in `Policies::choose` can be types or modules.
            // In `Row { value: 1 }`, the record name also lives in the type namespace.
            let target = if kind == ExpanderInputReadKind::ModulePath {
                ExpanderReadTarget::Module(written)
            } else if path.syntax().parent().is_some_and(|parent| {
                ast::Path::can_cast(parent.kind())
                    || ast::PathType::can_cast(parent.kind())
                    || ast::RecordExpr::can_cast(parent.kind())
            }) {
                ExpanderReadTarget::Type(written)
            } else {
                ExpanderReadTarget::Value(written)
            };
            reads.push(self.read(span, target));
        }
    }
}
