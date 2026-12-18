//! Pattern lowering and binding allocation for destructuring syntax.

use rg_ir_model::{BindingId, ExprId, FieldKey, Mutability, PatId, ScopeId, SourceId};
use rg_item_tree::TypeRef;
use rg_syntax::{
    AstNode as _,
    ast::{self, HasName as _, RangeItem as _},
};
use rg_text::Name;

use super::{PendingBindingResolution, body::BodyLowering};
use crate::body::{
    BindingData, BindingKind, BodyPath, LiteralKind, PatData, PatKind, RecordPatField,
};

/// A priori binding information from the syntactic position of an identifier pattern.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IdentPatBinding {
    /// Impossible to know whether this is a binding yet. Body resolution decides later.
    AmbiguousCandidate,
    /// This syntax position guarantees the identifier introduces a binding.
    SyntacticBinding,
}

#[derive(Debug, Clone)]
struct PatLoweringOptions {
    kind: BindingKind,
    annotation: Option<TypeRef>,
    alloc_bindings: bool,
    ident_binding: IdentPatBinding,
}

impl PatLoweringOptions {
    fn without_annotation(&self) -> Self {
        Self {
            kind: self.kind,
            annotation: None,
            alloc_bindings: self.alloc_bindings,
            ident_binding: self.ident_binding,
        }
    }
}

struct PatBindingRequest<'a> {
    syntax: &'a rg_syntax::SyntaxNode,
    name_location: SourceId,
    scope: ScopeId,
    kind: BindingKind,
    name: Name,
    annotation: Option<TypeRef>,
    resolution: PendingBindingResolution,
}

impl BodyLowering<'_> {
    pub(super) fn lower_pat(
        &mut self,
        pat: ast::Pat,
        scope: ScopeId,
        kind: BindingKind,
        annotation: Option<TypeRef>,
    ) -> (Option<PatId>, Vec<BindingId>) {
        let mut bindings = Vec::new();
        let pat = self.lower_pat_inner(pat, scope, kind, annotation, true, &mut bindings);
        (Some(pat), bindings)
    }

    // Note: some grammar positions are pattern-shaped without binding names, such
    // as range bounds that name constants. `alloc_bindings` preserves that source
    // shape without leaking fake locals into scope resolution.
    fn lower_pat_inner(
        &mut self,
        pat: ast::Pat,
        scope: ScopeId,
        kind: BindingKind,
        annotation: Option<TypeRef>,
        alloc_bindings: bool,
        bindings: &mut Vec<BindingId>,
    ) -> PatId {
        self.lower_pat_inner_with_ident_binding(
            pat,
            scope,
            PatLoweringOptions {
                kind,
                annotation,
                alloc_bindings,
                ident_binding: IdentPatBinding::AmbiguousCandidate,
            },
            bindings,
        )
    }

    fn lower_pat_inner_with_ident_binding(
        &mut self,
        pat: ast::Pat,
        scope: ScopeId,
        options: PatLoweringOptions,
        bindings: &mut Vec<BindingId>,
    ) -> PatId {
        // Keep copied patterns together, including modifiers in `User { ref name }`.
        let source = self.fragment_source(pat.syntax());
        let source = self.builder.sources.record(source);
        let kind = options.kind;
        let alloc_bindings = options.alloc_bindings;
        let ident_binding = options.ident_binding;
        let pat_kind = match pat {
            // Internal patterns stay unsupported unless needed to analyze stable code or std.
            ast::Pat::CfgPredPat(_) | ast::Pat::DerefPat(_) | ast::Pat::NotNull(_) => {
                PatKind::Unsupported
            }
            ast::Pat::BoxPat(pat) => {
                let Some(inner) = pat.pat() else {
                    return self.alloc_unsupported_pat(pat.syntax());
                };
                PatKind::Box {
                    pat: self.lower_pat_inner_with_ident_binding(
                        inner,
                        scope,
                        options.without_annotation(),
                        bindings,
                    ),
                }
            }
            ast::Pat::IdentPat(pat) => {
                let Some(name_ast) = pat.name() else {
                    return self.alloc_unsupported_pat(pat.syntax());
                };
                let name_location = self.source_location(name_ast.syntax().text_range());
                let name = Name::new(name_ast.text());
                let mode = Self::pat_binding_mode_from_ast(&pat);
                let ambiguous_path = pat
                    .is_simple_ident()
                    .then(|| BodyPath::unqualified_name(name.clone(), name_location));
                let subpat = pat.pat().map(|pat| {
                    self.lower_pat_inner(pat, scope, kind, None, alloc_bindings, bindings)
                });

                // Bare identifiers keep both meanings until body resolution can check the value
                // namespace. Syntax-known binding sites, such as parameters and record shorthand,
                // skip that ambiguity and materialize as bindings later.
                let binding = if !alloc_bindings {
                    None
                } else {
                    let resolution = if kind == BindingKind::Param
                        || ident_binding == IdentPatBinding::SyntacticBinding
                        || ambiguous_path.is_none()
                    {
                        PendingBindingResolution::AlwaysBinding
                    } else {
                        PendingBindingResolution::AmbiguousPattern
                    };
                    self.push_pat_binding(
                        PatBindingRequest {
                            syntax: pat.syntax(),
                            name_location,
                            scope,
                            kind,
                            name,
                            annotation: options.annotation.clone(),
                            resolution,
                        },
                        bindings,
                    )
                };

                PatKind::Binding {
                    mode,
                    binding,
                    subpat,
                    path: ambiguous_path,
                }
            }
            ast::Pat::OrPat(pat) => {
                let mut pats = Vec::new();
                for inner in pat.pats() {
                    let Some(inner) = self.cfg_enabled_pat(inner) else {
                        continue;
                    };
                    pats.push(self.lower_pat_inner(
                        inner,
                        scope,
                        kind,
                        None,
                        alloc_bindings,
                        bindings,
                    ));
                }
                PatKind::Or { pats }
            }
            ast::Pat::ParenPat(pat) => {
                let Some(inner) = pat.pat() else {
                    return self.alloc_unsupported_pat(pat.syntax());
                };
                return self.lower_pat_inner(
                    inner,
                    scope,
                    kind,
                    options.annotation.clone(),
                    alloc_bindings,
                    bindings,
                );
            }
            ast::Pat::RecordPat(pat) => {
                let field_list = pat.record_pat_field_list();
                let mut fields = Vec::new();
                for field in field_list.iter().flat_map(|field_list| field_list.fields()) {
                    let Some(field) = self.cfg.enabled_syntax(field) else {
                        continue;
                    };
                    let Some(field_name) = field.field_name() else {
                        continue;
                    };
                    let key_location = self.source_location(field_name.syntax().text_range());
                    let name = Name::new(field_name.text());
                    let key = FieldKey::Named(name.clone());
                    let location = self.source_location(field.syntax().text_range());
                    let syntax = Self::record_pat_field_syntax(&field);
                    let pat = if syntax.is_explicit() {
                        match field.pat() {
                            Some(inner) => self.lower_pat_inner(
                                inner,
                                scope,
                                kind,
                                None,
                                alloc_bindings,
                                bindings,
                            ),
                            None => self.alloc_unsupported_pat(field.syntax()),
                        }
                    } else {
                        match field.pat() {
                            Some(inner) => self.lower_record_shorthand_pat(
                                inner,
                                scope,
                                kind,
                                alloc_bindings,
                                bindings,
                            ),
                            None => self.alloc_unsupported_pat(field.syntax()),
                        }
                    };
                    fields.push(RecordPatField {
                        key,
                        key_location,
                        location,
                        syntax,
                        pat,
                    });
                }
                let rest = field_list
                    .as_ref()
                    .and_then(|field_list| field_list.rest_pat())
                    .and_then(|rest| self.cfg.enabled_syntax(rest))
                    .map(|rest| {
                        self.lower_pat_inner(
                            ast::Pat::RestPat(rest),
                            scope,
                            kind,
                            None,
                            alloc_bindings,
                            bindings,
                        )
                    });
                PatKind::Record {
                    path: pat
                        .path()
                        .and_then(|path| self.lower_body_path(path, scope)),
                    field_list_location: field_list
                        .as_ref()
                        .map(|field_list| self.source_location(field_list.syntax().text_range())),
                    fields,
                    rest,
                }
            }
            ast::Pat::RefPat(pat) => {
                let Some(inner) = pat.pat() else {
                    return self.alloc_unsupported_pat(pat.syntax());
                };
                PatKind::Ref {
                    mutability: Mutability::from_mut_token(pat.mut_token().is_some()),
                    pat: self.lower_pat_inner(inner, scope, kind, None, alloc_bindings, bindings),
                }
            }
            ast::Pat::SlicePat(pat) => {
                let mut fields = Vec::new();
                for inner in pat.pats() {
                    let Some(inner) = self.cfg_enabled_pat(inner) else {
                        continue;
                    };
                    fields.push(self.lower_pat_inner(
                        inner,
                        scope,
                        kind,
                        None,
                        alloc_bindings,
                        bindings,
                    ));
                }
                PatKind::Slice { fields }
            }
            ast::Pat::TuplePat(pat) => {
                let mut fields = Vec::new();
                for inner in pat.fields() {
                    let Some(inner) = self.cfg_enabled_pat(inner) else {
                        continue;
                    };
                    fields.push(self.lower_pat_inner(
                        inner,
                        scope,
                        kind,
                        None,
                        alloc_bindings,
                        bindings,
                    ));
                }
                PatKind::Tuple { fields }
            }
            ast::Pat::TupleStructPat(pat) => {
                let mut fields = Vec::new();
                for inner in pat.fields() {
                    let Some(inner) = self.cfg_enabled_pat(inner) else {
                        continue;
                    };
                    fields.push(self.lower_pat_inner(
                        inner,
                        scope,
                        kind,
                        None,
                        alloc_bindings,
                        bindings,
                    ));
                }
                PatKind::TupleStruct {
                    path: pat
                        .path()
                        .and_then(|path| self.lower_body_path(path, scope)),
                    fields,
                }
            }
            ast::Pat::PathPat(pat) => PatKind::Path {
                path: pat
                    .path()
                    .and_then(|path| self.lower_body_path(path, scope)),
            },
            ast::Pat::RestPat(_) => PatKind::Rest,
            ast::Pat::LiteralPat(pat) => PatKind::Literal {
                kind: pat
                    .literal()
                    .as_ref()
                    .map(Self::literal_kind_from_ast)
                    .unwrap_or(LiteralKind::Unknown),
                negated: pat.minus_token().is_some(),
            },
            ast::Pat::RangePat(pat) => PatKind::Range {
                start: pat
                    .start()
                    .map(|start| self.lower_pat_inner(start, scope, kind, None, false, bindings)),
                end: pat
                    .end()
                    .map(|end| self.lower_pat_inner(end, scope, kind, None, false, bindings)),
                kind: pat.op_kind().map(Self::pat_range_kind_from_ast),
            },
            ast::Pat::ConstBlockPat(pat) => PatKind::ConstBlock {
                expr: pat
                    .block_expr()
                    .map(|block| self.lower_const_block_pat_expr(block)),
            },
            ast::Pat::WildcardPat(_) => PatKind::Wildcard,
            ast::Pat::MacroPat(pat) => {
                return self
                    .lower_macro_pat(&pat, scope, options, bindings)
                    .unwrap_or_else(|| self.alloc_unsupported_pat(pat.syntax()));
            }
        };

        self.builder.alloc_pat(PatData {
            source,
            kind: pat_kind,
        })
    }

    fn lower_macro_pat(
        &mut self,
        pat: &ast::MacroPat,
        scope: ScopeId,
        options: PatLoweringOptions,
        bindings: &mut Vec<BindingId>,
    ) -> Option<PatId> {
        let call_source = self.fragment_source(pat.syntax());
        let call = pat.macro_call()?;
        let _expansion_scope = self.macro_expansion.expansion_scope()?;
        let module = self.macro_resolution_module();
        let origin = self.macro_call_origin();

        // Pattern expansion is best-effort. If the macro cannot be resolved or parsed as a
        // pattern, the caller keeps the original macro pattern as unsupported but buildable IR.
        let outcome = self
            .macro_expansion
            .expand_pat_call(module, call_source, origin.clone(), &call)
            .ok()
            .flatten()?;
        let expanded = self.record_macro_outcome(call_source, &call, origin, scope, outcome)?;

        // The expanded pattern should behave exactly like handwritten syntax in the same pattern
        // position, including binding allocation and ambiguity handling.
        Some(
            self.with_expanded_macro(call_source, expanded, |this, syntax| {
                this.lower_pat_inner_with_ident_binding(syntax, scope, options, bindings)
            }),
        )
    }

    fn push_pat_binding(
        &mut self,
        request: PatBindingRequest<'_>,
        bindings: &mut Vec<BindingId>,
    ) -> Option<BindingId> {
        let PatBindingRequest {
            syntax,
            name_location,
            scope,
            kind,
            name,
            annotation,
            resolution,
        } = request;

        // Multiple bindings with the same textual name can appear in or-patterns. Reuse the first
        // lowered binding so later occurrences do not look like value paths.
        if let Some(binding) = bindings.iter().copied().find(|binding| {
            self.builder.bindings.get(*binding).is_some_and(|binding| {
                binding
                    .name
                    .as_ref()
                    .is_some_and(|binding_name| binding_name == name.as_str())
            })
        }) {
            return Some(binding);
        }

        let source = self.source_id(syntax);
        let binding = self.builder.alloc_pending_binding(
            BindingData {
                source,
                name_location: Some(name_location),
                scope,
                kind,
                name: Some(name),
                annotation,
            },
            resolution,
        );
        bindings.push(binding);
        Some(binding)
    }

    fn lower_const_block_pat_expr(&mut self, block: ast::BlockExpr) -> ExprId {
        // Const-pattern expressions resolve as constant/value lookups, not as uses of bindings
        // introduced by the surrounding pattern. Give the block an isolated parent scope so its
        // own locals still work without inheriting pattern bindings.
        let const_scope = self.builder.alloc_scope(None);
        self.lower_block_expr(block, const_scope)
    }

    fn cfg_enabled_pat(&self, pat: ast::Pat) -> Option<ast::Pat> {
        let enabled = match ast::AnyHasAttrs::cast(pat.syntax().clone()) {
            Some(syntax) => self.cfg.is_syntax_enabled(&syntax),
            None => true,
        };

        enabled.then_some(pat)
    }

    fn lower_record_shorthand_pat(
        &mut self,
        pat: ast::Pat,
        scope: ScopeId,
        kind: BindingKind,
        alloc_bindings: bool,
        bindings: &mut Vec<BindingId>,
    ) -> PatId {
        // A colonless record field is still a real binding pattern: `User { ref name }` binds by
        // reference, and `User { mut name }` creates a mutable binding. The shorthand-specific rule
        // is that `User { Name }` names a field binding even though a standalone `Name` pattern may
        // resolve as a path-like unit variant.
        self.lower_pat_inner_with_ident_binding(
            pat,
            scope,
            PatLoweringOptions {
                kind,
                annotation: None,
                alloc_bindings,
                ident_binding: IdentPatBinding::SyntacticBinding,
            },
            bindings,
        )
    }

    fn alloc_unsupported_pat(&mut self, syntax: &rg_syntax::SyntaxNode) -> PatId {
        let source = self.source_id(syntax);
        self.builder.alloc_pat(PatData {
            source,
            kind: PatKind::Unsupported,
        })
    }
}
