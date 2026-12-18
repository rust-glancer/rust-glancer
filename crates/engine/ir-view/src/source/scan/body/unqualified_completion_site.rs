//! Unqualified completion site scanning over Body IR.
//!
//! This scanner recognizes single-segment type, value, and pattern paths and retains the lexical
//! cutoff that prevents later bindings from entering scope. Type paths inside body-local item
//! signatures keep that item's generic owner, and ambiguous identifier patterns keep the binding
//! whose inferred type can suggest enum variants. Request-local syntax can use the same scanner to
//! recover a scope when no ordinary Body IR path survived.
//!
//! ```text
//! let value: Us$0;       type names and visible generics
//! let value = inp$0;     value names before this source position
//! match value { Sta$0 }  constructors, with expected type when available
//! let _: [u8; LI$0];     request-local const syntax attached to a body scope
//! module::it$0;          not handled here: candidates come from `module`
//! ```

use rg_body_ir::{BodyPath, BodySourceStore, BodyView, ExprKind, PatKind, StmtKind};
use rg_def_map::ItemSourceKind;
use rg_ir_model::{BindingId, BodyRef, DefMapRef, GenericDefRef, ScopeId, Span};
use rg_item_tree::{SourceLocations, TypePath};
use rg_semantic_ir::{SemanticItemSource, SemanticItemView};
use rg_source::ReadError;

use super::{
    BodyCompletionScanner, BodyUnqualifiedNameContext, PatternCompletionKind,
    UnqualifiedCompletionSite, sites::BodyScanSites,
};
use crate::source::scan::{
    NarrowestSourceSite, TypeNamePosition,
    type_path::{TypePathCompletionSite, identifier_prefix_at},
};

impl BodyCompletionScanner<'_, '_> {
    /// Returns the smallest type or value name prefix that accepts completions.
    pub(crate) fn site_at_name(&self) -> Result<Option<UnqualifiedCompletionSite>, ReadError> {
        let mut best = NarrowestSourceSite::new();

        for (body_ref, body) in self.bodies(None)? {
            let items = self.body_ir.all_items(DefMapRef::Body(body_ref))?;
            self.scan_type_names(body_ref, body, &items, &mut best);
            self.scan_value_names(body_ref, body, &mut best);
            self.scan_pattern_names(body_ref, body, &mut best);
        }

        Ok(best.finish())
    }

    /// Attaches request-local identifier syntax to the nearest indexed body scope.
    ///
    /// Some domains, notably const expressions, retain their source range outside Body IR's
    /// ordinary path walkers. The syntax classifier owns the spelling while this method supplies
    /// only lexical scope, generic ownership, and source-order visibility.
    ///
    /// `body_owner_start` is used for speculative syntax whose recovered body ends before the
    /// cursor. Matching the declaration's start reconnects that spelling to the original body
    /// without treating every body in the file as a possible owner.
    pub(crate) fn site_at_syntax_name(
        &self,
        context: BodyUnqualifiedNameContext,
        member_prefix_span: Span,
        member_prefix: String,
        body_owner_start: Option<u32>,
    ) -> Result<Option<UnqualifiedCompletionSite>, ReadError> {
        let mut best = NarrowestSourceSite::new();

        for (body_ref, body) in self.bodies(body_owner_start)? {
            // Methods rewritten by one attribute share the same input range. Only use a
            // generated method's scope if some copied syntax encloses the cursor.
            let mut scope = body.source().is_written().then(|| body.param_scope());
            let mut visible_bindings = Self::binding_cutoff_at(body, self.offset);
            let mut source_len = body.source_bounds().len();

            // A real enclosing expression is the strongest scope fact for empty call arguments
            // and similar recovered children. Broad block expressions use their inner scope but
            // derive the binding cutoff from source order so earlier statements remain visible.
            for expr in body.exprs() {
                let (location, expr_scope) = match expr.kind {
                    ExprKind::Block { scope_location, .. } => (scope_location, expr.scope),
                    ExprKind::Closure { scope, .. } => (expr.source, scope),
                    _ => (expr.source, expr.scope),
                };
                let source = body.source_at(location);
                if !source.is_exact_in_file(self.file_id)
                    || !source.span.touches(self.offset)
                    || source.span.len() > source_len
                {
                    continue;
                }
                scope = Some(expr_scope);
                visible_bindings = if matches!(&expr.kind, ExprKind::Block { .. }) {
                    Self::binding_cutoff_at(body, self.offset)
                } else {
                    expr.visible_bindings
                };
                source_len = source.span.len();
            }

            // Missing let annotations and initializers may have no expression node. The statement
            // still preserves their lexical scope and the bindings introduced by that let, which
            // must not be visible within its own initializer.
            for statement in body.statements() {
                let source = body.source_at(statement.source);
                if !source.is_exact_in_file(self.file_id)
                    || !source.span.touches(self.offset)
                    || source.span.len() > source_len
                {
                    continue;
                }
                if let StmtKind::Let {
                    scope: statement_scope,
                    bindings,
                    ..
                } = &statement.kind
                {
                    scope = Some(*statement_scope);
                    visible_bindings = bindings
                        .iter()
                        .map(|binding| binding.0)
                        .min()
                        .unwrap_or_else(|| Self::binding_cutoff_at(body, self.offset));
                    source_len = source.span.len();
                }
            }

            let Some(scope) = scope else {
                continue;
            };
            let generic_owner = self.empty_site_generic_owner(body_ref, body)?;
            best.consider(
                UnqualifiedCompletionSite {
                    body: body_ref,
                    scope,
                    member_prefix_span,
                    member_prefix: member_prefix.clone(),
                    context,
                    generic_owner,
                    expected_type_binding: None,
                    visible_bindings,
                },
                source_len,
            );
        }

        Ok(best.finish())
    }

    fn binding_cutoff_at(body: BodyView<'_>, offset: u32) -> usize {
        body.bindings()
            .iter()
            .position(|binding| body.source_at(binding.source).span.start >= offset)
            .unwrap_or_else(|| body.bindings().len())
    }

    /// Finds a body-local declaration that owns the empty type position, if any.
    fn empty_site_generic_owner(
        &self,
        body_ref: BodyRef,
        body: BodyView<'_>,
    ) -> Result<Option<GenericDefRef>, ReadError> {
        let items = self.body_ir.all_items(DefMapRef::Body(body_ref))?;
        let mut best = NarrowestSourceSite::new();
        for item in items {
            let ItemSourceKind::Body(source) = item.source().kind else {
                continue;
            };
            if source.body != body_ref {
                continue;
            }
            let Some(source_item) = body.source_item(source.item) else {
                continue;
            };
            let Some(span) = body
                .sources()
                .location(source_item.location)
                .map(|location| location.span)
            else {
                continue;
            };
            if source_item.file_id == self.file_id && span.touches(self.offset) {
                best.consider(GenericDefRef::from(item.item()), span.len());
            }
        }
        Ok(best.finish())
    }

    /// Scans body-local type annotations, including nested generic arguments.
    fn scan_type_names(
        &self,
        body_ref: BodyRef,
        body: BodyView<'_>,
        items: &[SemanticItemView<'_>],
        best: &mut NarrowestSourceSite<UnqualifiedCompletionSite>,
    ) {
        let sites = BodyScanSites::exact(body);
        sites.walk_type_paths(Some(self.file_id), |site| {
            if let Some(completion_site) = self.site_for_unqualified_type_path(
                body_ref,
                site.scope,
                site.visible_bindings,
                Self::generic_owner(items, body_ref, site.owner_item),
                site.path,
                site.position,
                body.sources(),
            ) {
                best.consider(
                    completion_site,
                    body.sources()
                        .editable_span(site.path.location)
                        .map_or(u32::MAX, |span| span.len()),
                );
            }
        });
    }

    /// Scans expression paths where value-namespace completions can appear.
    fn scan_value_names(
        &self,
        body_ref: BodyRef,
        body: BodyView<'_>,
        best: &mut NarrowestSourceSite<UnqualifiedCompletionSite>,
    ) {
        for expr_data in body.exprs() {
            if !body
                .source_at(expr_data.source)
                .is_exact_in_file(self.file_id)
            {
                continue;
            }
            match &expr_data.kind {
                ExprKind::Path { path }
                | ExprKind::Record {
                    path: Some(path), ..
                } => {
                    self.scan_unqualified_path(
                        body.sources(),
                        body_ref,
                        expr_data.scope,
                        expr_data.visible_bindings,
                        path,
                        BodyUnqualifiedNameContext::Value,
                        None,
                        best,
                    );
                }
                _ => {}
            }
        }
    }

    /// Scans every pattern source owned by the body, including function and closure parameters.
    ///
    /// An unresolved identifier pattern is lowered as a binding. Keeping that binding id lets
    /// candidate assembly reuse its already-inferred expected type for enum-variant suggestions.
    fn scan_pattern_names(
        &self,
        body_ref: BodyRef,
        body: BodyView<'_>,
        best: &mut NarrowestSourceSite<UnqualifiedCompletionSite>,
    ) {
        let visible_bindings = body.bindings().len();
        BodyScanSites::exact(body).walk_pats(Some(self.file_id), Some(self.offset), |site| {
            let (path, kind, expected_type_binding) = match &site.data.kind {
                PatKind::Record { path, .. } => (
                    path.as_ref(),
                    PatternCompletionKind::RecordConstructor,
                    None,
                ),
                PatKind::TupleStruct { path, .. } => {
                    (path.as_ref(), PatternCompletionKind::TupleConstructor, None)
                }
                PatKind::Path { path } => (path.as_ref(), PatternCompletionKind::Name, None),
                PatKind::Binding { binding, path, .. } => {
                    (path.as_ref(), PatternCompletionKind::Name, *binding)
                }
                PatKind::Tuple { .. }
                | PatKind::Or { .. }
                | PatKind::Slice { .. }
                | PatKind::Ref { .. }
                | PatKind::Box { .. }
                | PatKind::Rest
                | PatKind::Literal { .. }
                | PatKind::Range { .. }
                | PatKind::ConstBlock { .. }
                | PatKind::Wildcard
                | PatKind::Unsupported => return,
            };

            if let Some(path) = path {
                self.scan_unqualified_path(
                    body.sources(),
                    body_ref,
                    site.scope,
                    visible_bindings,
                    path,
                    BodyUnqualifiedNameContext::Pattern(kind),
                    expected_type_binding,
                    best,
                );
                return;
            }

            let Some(binding) = expected_type_binding else {
                return;
            };
            let Some(binding_data) = body.binding(binding) else {
                return;
            };
            let Some(span) = body.sources().editable_span(binding_data.name_location) else {
                return;
            };
            if !span.touches(self.offset) {
                return;
            }

            best.consider(
                UnqualifiedCompletionSite {
                    body: body_ref,
                    scope: site.scope,
                    member_prefix_span: span,
                    member_prefix: identifier_prefix_at(
                        binding_data.name.as_deref().unwrap_or_default(),
                        span,
                        self.offset,
                    ),
                    context: BodyUnqualifiedNameContext::Pattern(kind),
                    generic_owner: None,
                    expected_type_binding: Some(binding),
                    visible_bindings,
                },
                body.span(site.data.source).len(),
            );
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn site_for_unqualified_type_path(
        &self,
        body: BodyRef,
        scope: ScopeId,
        visible_bindings: usize,
        generic_owner: Option<GenericDefRef>,
        path: &TypePath,
        position: TypeNamePosition,
        locations: &dyn SourceLocations,
    ) -> Option<UnqualifiedCompletionSite> {
        // This scanner owns only complete unqualified paths. The first segment of a longer path
        // needs qualified-path recovery policy before it can safely use lexical candidates.
        if path.segments.len() != 1 {
            return None;
        }
        let TypePathCompletionSite::Unqualified {
            member_prefix_span,
            member_prefix,
            position,
        } = TypePathCompletionSite::at(path, self.offset, position, locations)?
        else {
            return None;
        };

        Some(UnqualifiedCompletionSite {
            body,
            scope,
            member_prefix_span,
            member_prefix,
            context: BodyUnqualifiedNameContext::Type(position),
            generic_owner,
            expected_type_binding: None,
            visible_bindings,
        })
    }

    /// Maps syntax retained by the parent body back to the declaration that owns its generics.
    ///
    /// The lookup only runs after a type path touches the cursor. Body-local item stores are
    /// deliberately small and file-sharded, so a linear scan avoids a retained reverse index used
    /// solely by this point query.
    fn generic_owner(
        items: &[SemanticItemView<'_>],
        body: BodyRef,
        owner_item: Option<rg_item_tree::ItemTreeId>,
    ) -> Option<GenericDefRef> {
        let owner_item = owner_item?;
        items
            .iter()
            .find(|item| {
                matches!(
                    item.source().kind,
                    ItemSourceKind::Body(source)
                        if source.body == body && source.item == owner_item
                )
            })
            .map(|item| item.item().into())
    }

    #[allow(clippy::too_many_arguments)]
    fn scan_unqualified_path(
        &self,
        sources: &BodySourceStore,
        body: BodyRef,
        scope: ScopeId,
        visible_bindings: usize,
        path: &BodyPath,
        context: BodyUnqualifiedNameContext,
        expected_type_binding: Option<BindingId>,
        best: &mut NarrowestSourceSite<UnqualifiedCompletionSite>,
    ) {
        let Some(def_map_path) = path.as_def_map_path() else {
            return;
        };
        if !def_map_path.is_relative() || path.segment_count() != 1 {
            return;
        }
        let Some(span) = sources.editable_span(path.segment_location(0)) else {
            return;
        };
        if !span.touches(self.offset) {
            return;
        }

        best.consider(
            UnqualifiedCompletionSite {
                body,
                scope,
                member_prefix_span: span,
                member_prefix: identifier_prefix_at(
                    def_map_path.single_name().unwrap_or_default(),
                    span,
                    self.offset,
                ),
                context,
                generic_owner: None,
                expected_type_binding,
                visible_bindings,
            },
            sources.span(path.location).len(),
        );
    }
}
