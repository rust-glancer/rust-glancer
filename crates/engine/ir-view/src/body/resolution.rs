//! Body-owned semantic resolution behind the view facade.
//!
//! A body id and lexical scope are needed to resolve type paths, value paths, enum variants,
//! methods, and rich associated qualifiers such as `Widget::<u8>` or `<T as Factory>`. The actual
//! algorithms still live in Body IR; this adapter constructs their shared context in one place and
//! preserves body-local modules and impl overlays for `ir-view` callers.

use std::{collections::HashSet, time::Instant};

use anyhow::Context as _;
use rg_body_ir::{
    BodyAssociatedPathPrefix, BodyResolutionContext, BodyView, ExprKind, ExprWrapperKind,
};
use rg_def_map::NamespaceSet;
use rg_ir_model::{
    BodyRef, DefMapRef, EnumVariantRef, ExprId, FieldRef, FunctionRef, ModuleId, ModuleRef, Path,
    ScopeId, TraitDefRef,
    identity::{DeclarationRef, ExprRef, LexicalScopeRef},
};
use rg_item_tree::{GenericArg, TypeRef};
use rg_semantic_ir::{ItemLookupQuery, TypePathResolution};
use rg_text::Name;
use rg_ty::{
    Ty,
    lookup::{AssociatedItemCandidateRef, ItemPathQuery, MemberMethodCandidateRef},
    lowering::TypePathResolver,
    signature::{CallableSignature, SemanticSignatureQuery},
};

use crate::IndexedViewDb;

/// Runs body-aware resolution queries for view projections.
pub(crate) struct BodyResolutionView<'a, 'db> {
    db: &'a IndexedViewDb<'db>,
}

impl<'a, 'db> BodyResolutionView<'a, 'db> {
    pub(crate) fn new(db: &'a IndexedViewDb<'db>) -> Self {
        Self { db }
    }

    fn body_with_lookup(
        &self,
        body_ref: BodyRef,
    ) -> anyhow::Result<Option<(BodyView<'_>, ItemLookupQuery<'_>)>> {
        let Some(body) = self
            .db
            .body_ir
            .body(body_ref)
            .context("load body for resolution")?
        else {
            return Ok(None);
        };
        let item_lookup_query = self
            .db
            .item_lookup_query(body_ref.crate_ref)
            .context("assemble item lookup query for body resolution")?;

        Ok(Some((body, item_lookup_query)))
    }

    /// Resolves a type path while keeping the common lexical lookup on the exact-read path.
    ///
    /// Ordinary names return before visibility-wide item lookup is assembled. `Self`, associated
    /// aliases, and unresolved lexical paths continue through the complete body resolution context.
    pub(crate) fn type_path_resolution(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        path: &Path,
    ) -> anyhow::Result<Option<TypePathResolution>> {
        let Some(body) = self
            .db
            .body_ir
            .body(body_ref)
            .context("load body type path")?
        else {
            return Ok(None);
        };

        // Paths such as `App` or `bevy::prelude::App` already have an identity in DefMap. Resolve
        // them from the lexical body scope first so the query reads only the DefMap and item stores
        // on that path. Associated aliases and `Self` need the richer context built below.
        let from = ModuleRef {
            origin: DefMapRef::Body(body_ref),
            module: ModuleId(scope.0),
        };
        let item_paths = ItemPathQuery::new(self.db, self.db);
        let direct_resolution = item_paths
            .resolve_lexical_type_path(from, path)
            .context("resolve lexical body type path")?;
        if !matches!(direct_resolution, TypePathResolution::Unknown) {
            return Ok(Some(direct_resolution));
        }

        let item_lookup_query = self
            .db
            .item_lookup_query(body_ref.crate_ref)
            .context("assemble item lookup query for body type path")?;

        Ok(Some(
            BodyResolutionContext::new(
                self.db,
                self.db,
                body_ref,
                body.structure(),
                &item_lookup_query,
                self.db.cancellation().clone(),
            )
            .type_path_query()
            .resolve_in_scope(scope, path)
            .context("resolve body type path")?,
        ))
    }

    /// Lower a complete source type without dropping its written generic arguments.
    pub(crate) fn type_ref_ty(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        type_ref: &TypeRef,
    ) -> anyhow::Result<Option<Ty>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body type reference context")?
        else {
            return Ok(None);
        };

        Ok(Some(
            BodyResolutionContext::new(
                self.db,
                self.db,
                body_ref,
                body.structure(),
                &item_lookup_query,
                self.db.cancellation().clone(),
            )
            .resolve_type_ref(scope, type_ref)
            .context("lower body type reference")?,
        ))
    }

    /// Resolve an enum variant selected through a body-local type path.
    pub(crate) fn type_path_enum_variant(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        path: &Path,
    ) -> anyhow::Result<Option<EnumVariantRef>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body enum variant context")?
        else {
            return Ok(None);
        };

        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &item_lookup_query,
            self.db.cancellation().clone(),
        )
        .type_path_query()
        .resolve_enum_variant_in_scope(scope, path, NamespaceSet::TYPES)
        .map_err(Into::into)
    }

    /// Find declarations for a body value path without local binding ordering.
    pub(crate) fn nonlocal_value_path_declarations(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        path: &Path,
    ) -> anyhow::Result<Vec<DeclarationRef>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body value path context")?
        else {
            return Ok(Vec::new());
        };

        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &item_lookup_query,
            self.db.cancellation().clone(),
        )
        .value_paths()
        .resolve_nonlocal_path_declarations(scope, path)
        .context("resolve nonlocal body value declarations")
    }

    /// Resolve the type of a body value path without local binding ordering.
    pub(crate) fn nonlocal_value_path_ty(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        path: &Path,
    ) -> anyhow::Result<Ty> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body value type context")?
        else {
            return Ok(Ty::Unknown);
        };

        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &item_lookup_query,
            self.db.cancellation().clone(),
        )
        .value_paths()
        .resolve_nonlocal_path_ty(scope, path)
        .context("resolve nonlocal body value type")
    }

    /// Ask Body IR for the parameter type with the active argument treated as an empty slot.
    pub(crate) fn call_argument_ty(
        &self,
        body_ref: BodyRef,
        argument: ExprId,
    ) -> anyhow::Result<Option<Ty>> {
        let Some((body, lookup)) = self.body_with_lookup(body_ref)? else {
            return Ok(None);
        };
        let context = BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &lookup,
            self.db.cancellation().clone(),
        );
        Ok(Some(context.infer_call_argument_ty(argument)?))
    }

    /// Resolve a body-local signature and its bounds where the item was declared.
    pub(crate) fn with_type_resolver<T>(
        &self,
        body_ref: BodyRef,
        read: impl FnOnce(&dyn TypePathResolver) -> anyhow::Result<Option<T>>,
    ) -> anyhow::Result<Option<T>> {
        let Some((body, lookup)) = self.body_with_lookup(body_ref)? else {
            return Ok(None);
        };
        let context = BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &lookup,
            self.db.cancellation().clone(),
        );
        read(&context)
    }

    pub(crate) fn function_signature(
        &self,
        body_ref: BodyRef,
        function: FunctionRef,
    ) -> anyhow::Result<Option<CallableSignature>> {
        self.with_type_resolver(body_ref, |resolver| {
            Ok(
                SemanticSignatureQuery::with_resolver(self.db, self.db, resolver)
                    .function(function)?,
            )
        })
    }

    /// Lower a body-local field with access to the surrounding module where it was declared.
    pub(crate) fn declared_field_ty(
        &self,
        body_ref: BodyRef,
        field: FieldRef,
    ) -> anyhow::Result<Option<Ty>> {
        self.with_type_resolver(body_ref, |resolver| {
            SemanticSignatureQuery::with_resolver(self.db, self.db, resolver)
                .field_ty(field)
                .context("lower body-local field type")
        })
    }

    pub(crate) fn field_access_ty(
        &self,
        expr: ExprRef,
        field: FieldRef,
    ) -> anyhow::Result<Option<Ty>> {
        let body_ref = expr.body_ir();
        let Some((body, item_lookup_query)) = self.body_with_lookup(body_ref)? else {
            return Ok(None);
        };
        let mut expr_id = expr.expr_id();
        let (base, key) = loop {
            match body.expr(expr_id).map(|expr| &expr.kind) {
                Some(ExprKind::Field {
                    base: Some(base),
                    field: Some(key),
                    ..
                }) => break (*base, key),
                Some(ExprKind::Wrapper {
                    kind: ExprWrapperKind::Paren,
                    inner: Some(inner),
                }) => {
                    expr_id = *inner;
                }
                _ => return Ok(None),
            }
        };
        // The field expression's saved type can include a coercion. Its receiver still carries
        // the generic arguments and deref information needed to recover the projected type.
        let Some(receiver) = body.expr_ty(base) else {
            return Ok(None);
        };
        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &item_lookup_query,
            self.db.cancellation().clone(),
        )
        .fields()
        .field_access_ty(receiver, key, field)
        .context("project field access type")
    }

    /// Return fields using the body's assumptions and declaration overlay during autoderef.
    pub(crate) fn field_candidates_for_ty(
        &self,
        body_ref: BodyRef,
        ty: &Ty,
        expected: Option<&Ty>,
    ) -> anyhow::Result<Vec<(FieldRef, bool)>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body field context")?
        else {
            return Ok(Vec::new());
        };
        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &item_lookup_query,
            self.db.cancellation().clone(),
        )
        .fields()
        .field_candidates_for_ty(ty, expected)
        .context("resolve body field candidates")
    }

    /// Return body-aware method refs for a receiver type.
    pub(crate) fn method_candidate_refs_for_ty(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        ty: &Ty,
        name: Option<&str>,
        expected: Option<(&Ty, &[GenericArg])>,
    ) -> anyhow::Result<Option<Vec<MemberMethodCandidateRef>>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body method context")?
        else {
            return Ok(None);
        };

        Ok(Some(
            BodyResolutionContext::new(
                self.db,
                self.db,
                body_ref,
                body.structure(),
                &item_lookup_query,
                self.db.cancellation().clone(),
            )
            .methods()
            .method_candidates_for_ty(scope, ty, name, expected)
            .context("resolve body method candidates")?,
        ))
    }

    pub(crate) fn extension_methods_for_ty<'name>(
        &self,
        scope: LexicalScopeRef,
        ty: &Ty,
        names: impl Iterator<Item = &'name (Name, TraitDefRef)>,
        budget: Option<(&mut usize, Instant)>,
        expected: Option<(&Ty, &[GenericArg])>,
    ) -> anyhow::Result<Vec<MemberMethodCandidateRef>> {
        let body_ref = scope.body_ir();
        let Some((body, item_lookup_query)) = self.body_with_lookup(body_ref)? else {
            return Ok(Vec::new());
        };
        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &item_lookup_query,
            self.db.cancellation().clone(),
        )
        .methods()
        .extension_methods_for_ty(scope.scope_id(), ty, names, budget, expected)
        .context("resolve extension methods")
    }

    /// Resolve all associated declarations that may follow a body-owned type-shaped qualifier.
    ///
    /// The prefix preserves forms a DefMap path cannot carry, including `Widget::<u8>` and
    /// `<T as Factory>`. Lookup combines nominal items, visible trait bounds, and body-local impl
    /// overlays; the view layer later collapses duplicate declaration identities.
    pub(crate) fn associated_item_candidate_refs(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        prefix: &BodyAssociatedPathPrefix,
        expected: Option<(&Ty, &[GenericArg])>,
    ) -> anyhow::Result<Option<Vec<AssociatedItemCandidateRef>>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body associated item context")?
        else {
            return Ok(None);
        };

        Ok(Some(
            BodyResolutionContext::new(
                self.db,
                self.db,
                body_ref,
                body.structure(),
                &item_lookup_query,
                self.db.cancellation().clone(),
            )
            .associated_item_candidates(scope, prefix, expected)
            .context("resolve body associated item candidates")?,
        ))
    }

    pub(crate) fn functions_with_matching_return(
        &self,
        scope: LexicalScopeRef,
        functions: impl IntoIterator<Item = FunctionRef>,
        expected: (&Ty, &[GenericArg]),
    ) -> anyhow::Result<HashSet<FunctionRef>> {
        let mut functions = functions.into_iter().peekable();
        if functions.peek().is_none() {
            return Ok(HashSet::new());
        }
        let body_ref = scope.body_ir();
        let Some((body, lookup)) = self.body_with_lookup(body_ref)? else {
            return Ok(HashSet::new());
        };
        BodyResolutionContext::new(
            self.db,
            self.db,
            body_ref,
            body.structure(),
            &lookup,
            self.db.cancellation().clone(),
        )
        .functions_with_matching_return(scope.scope_id(), functions, expected)
        .context("match call result in body scope")
    }

    /// Resolve declarations from the trait used by an associated type binding.
    ///
    /// In `Iterator<It$0 = u8>`, the qualifier is a trait constraint, not a receiver for general
    /// `Iterator::` lookup. This narrower query therefore walks only the resolved trait and its
    /// supertraits.
    pub(crate) fn trait_associated_item_candidate_refs(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        trait_ref: &TypeRef,
    ) -> anyhow::Result<Option<Vec<AssociatedItemCandidateRef>>> {
        let Some((body, item_lookup_query)) = self
            .body_with_lookup(body_ref)
            .context("load body trait item context")?
        else {
            return Ok(None);
        };

        Ok(Some(
            BodyResolutionContext::new(
                self.db,
                self.db,
                body_ref,
                body.structure(),
                &item_lookup_query,
                self.db.cancellation().clone(),
            )
            .trait_associated_item_candidates(scope, trait_ref)
            .context("resolve body trait item candidates")?,
        ))
    }
}
