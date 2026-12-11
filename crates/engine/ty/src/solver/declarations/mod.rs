//! Declaration access at the boundary between semantic storage and the compiler solver.
//!
//! The provider reuses Glancer's lowering and lookup. A source failure exits through the
//! enclosing operation because compiler callbacks have no error return.

mod stored;

use std::{
    cell::RefCell,
    panic::{self, AssertUnwindSafe},
    sync::{Arc, Mutex},
};

use rg_def_map::DefMapSource;
use rg_ir_model::{
    AssocItemId, DefMapRef, GenericDefRef, GenericParamRef, ImplRef, ItemOwner, OpaqueTyId,
    TraitDefRef, TraitImplRef, TypeAliasRef, TypeDefId, TypeDefRef,
};
use rg_item_tree::{ImplPolarity, LangItem as ItemLangItem};
use rg_semantic_ir::{AssociatedItemFilter, SemanticItemSource, TypePathContext};
use rg_source::ReadError;
use rg_std::Cancelable;
use rustc_type_ir::{
    ClauseKind,
    inherent::IntoKind as _,
    lang_items::{SolverAdtLangItem, SolverProjectionLangItem, SolverTraitLangItem},
};

use self::stored::StoredDeclarations;
use super::{
    CallableSignature, Clause, DefId, ImplHeader, InferenceSubstitution, InferenceTable, List,
    ProjectionTy, Solver, SolverInterner, SolverStorage, TraitApplication, Ty, TyShape,
    profile::SolverProfile, types::AdtDef,
};
use crate::{
    FnDefRef, TyContext,
    lookup::{ItemPathQuery, TraitImplFilter},
    lowering::{TypeLoweringAnchor, TypeLoweringEnv, TypeLoweringQuery, TypePathResolver},
};

/// Facts that can be read without resolving a type or a bound. For example, identifying the
/// parent trait of `Iterator::Item` must not lower `Item`'s default type or the trait's predicates.
/// Generic parameter identity and order also come from syntax, not from instantiated types.
pub(crate) struct DeclarationMetadata {
    pub name: String,
    pub generics: Vec<GenericParamRef>,
    pub parent_count: usize,
    pub parent: Option<DefId>,
    pub lang_item: Option<LangItem>,
    pub kind: DeclarationKind,
}

pub(crate) enum DeclarationKind {
    Adt(AdtDef),
    Trait {
        is_auto: bool,
        is_unsafe: bool,
        associated_types: Vec<DefId>,
    },
    /// Method lookup checks the impl's polarity before comparing receiver types. Reading
    /// it from the header lets that check leave the member store unopened.
    Impl {
        polarity: ImplPolarity,
    },
    Alias {
        has_value: bool,
    },
    Other,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum LangItem {
    Trait(SolverTraitLangItem),
    Projection(SolverProjectionLangItem),
    Adt(SolverAdtLangItem),
    Deref,
    DerefMut,
    DerefTarget,
    FnOnceOutput,
}

/// Supply declaration metadata, types, and bounds to the solver as separate reads.
///
/// For `impl Widget where Self::Item: Clone`, lowering the bound needs to find `Item` in the
/// impl. That lookup needs the impl's receiver, so reading a header must work without reading
/// the predicates whose lowering requested it.
pub(crate) trait DeclarationProvider {
    fn metadata(&self, id: DefId) -> Option<Arc<DeclarationMetadata>>;
    /// Once an impl is selected, find the alias whose value the solver should instantiate.
    /// This can be the trait's own alias when the impl inherits its default.
    fn associated_type_definition_for_impl(
        &self,
        impl_ref: ImplRef,
        trait_alias: TypeAliasRef,
    ) -> Option<TypeAliasRef>;
    fn impl_header<'s>(&self, cx: SolverInterner<'s>, id: ImplRef) -> Option<ImplHeader<'s>>;
    fn callable_signature<'s>(
        &self,
        cx: SolverInterner<'s>,
        id: FnDefRef,
    ) -> Option<CallableSignature<'s>>;
    fn predicates<'s>(&self, cx: SolverInterner<'s>, id: DefId) -> Option<List<'s, Clause<'s>>>;
    fn bounds<'s>(&self, cx: SolverInterner<'s>, id: DefId) -> Option<List<'s, Clause<'s>>>;
    fn alias_value<'s>(&self, cx: SolverInterner<'s>, id: TypeAliasRef) -> Option<Ty<'s>>;
    fn field_tys<'s>(&self, cx: SolverInterner<'s>, id: TypeDefRef) -> Option<List<'s, Ty<'s>>>;
    fn impls(&self, trait_id: TraitDefRef, filter: TraitImplFilter) -> Option<Vec<ImplRef>>;
    fn lang_item(&self, item: LangItem) -> Option<DefId>;
    fn check_cancelled(&self);
}

/// Supplies the lexical context needed by solver declarations and standalone editor queries.
/// Saved item queries have only crate declarations; body queries also expose their local impls
/// and the generic owner's assumptions.
/// For example, solving inside `fn f<T: Clone>()` must see `T: Clone` and any impls declared in
/// a surrounding block, even though neither comes from a crate-wide impl search.
pub trait SolverScope: TypePathResolver {
    fn local_trait_impls(&self, _trait_ref: TraitDefRef) -> Result<Vec<TraitImplRef>, ReadError> {
        Ok(Vec::new())
    }

    fn generic_owner(&self) -> Option<GenericDefRef> {
        None
    }

    /// Reuse declarations only while the source snapshot and lexical resolver stay the same.
    /// A body or edited overlay must receive a fresh cache when its context is constructed.
    fn declaration_cache(&self) -> Option<&DeclarationCache> {
        None
    }
}

impl<R: SolverScope + ?Sized> SolverScope for &R {
    fn local_trait_impls(&self, trait_ref: TraitDefRef) -> Result<Vec<TraitImplRef>, ReadError> {
        R::local_trait_impls(*self, trait_ref)
    }

    fn generic_owner(&self) -> Option<GenericDefRef> {
        R::generic_owner(*self)
    }

    fn declaration_cache(&self) -> Option<&DeclarationCache> {
        R::declaration_cache(*self)
    }
}

impl<'query, D, I> SolverScope for ItemPathQuery<'query, D, I>
where
    D: DefMapSource,
    I: SemanticItemSource<'query>,
{
}

/// Owned declaration data shared by operations in one immutable lexical context.
///
/// A type path such as `Self::Item` is lowered through the caller's resolver. Even a saved
/// declaration identity may see an edited impl, so this cache belongs to the body context rather
/// than a crate or a process. Compiler types and inference answers never enter this cache.
#[derive(Clone, Default)]
pub struct DeclarationCache {
    entries: Arc<Mutex<StoredDeclarations>>,
}

/// Load and lower declaration data for a body or editor query using its semantic snapshot
/// and path resolver.
///
/// Separate operations in the same lexical context can reuse owned data from `DeclarationCache`.
/// Each operation imports the requested parts into its own interner, where they live until that
/// operation ends.
///
/// Compiler callbacks ask for declarations as they explore a goal. This provider loads those
/// declarations on demand, using the same path resolver as the body or editor query. If a read
/// fails, the provider keeps the source error while unwinding to its own solver boundary.
pub struct SemanticDeclarations<'a, 'query, D, I> {
    paths: &'a ItemPathQuery<'query, D, I>,
    resolver: &'a dyn TypePathResolver,
    // Only operations that evaluate goals need impl discovery and a use-site solver scope.
    #[allow(clippy::type_complexity)]
    solving: Option<(&'a TyContext<'query, D, I>, &'a dyn SolverScope)>,
    shared: Option<&'a DeclarationCache>,
    error: RefCell<Option<ReadError>>,
    profile: RefCell<SolverProfile>,
}

impl<'a, 'query, D, I> SemanticDeclarations<'a, 'query, D, I>
where
    D: DefMapSource,
    I: SemanticItemSource<'query>,
{
    pub fn new(context: &'a TyContext<'query, D, I>, resolver: &'a dyn SolverScope) -> Self {
        Self {
            paths: context.item_paths(),
            resolver,
            solving: Some((context, resolver)),
            shared: resolver.declaration_cache(),
            error: RefCell::new(None),
            profile: RefCell::default(),
        }
    }

    /// Independent source queries need declaration identities and generic metadata, but do
    /// not search for impls or evaluate goals. They use the same provider and lowering code with
    /// no use-site solver context. This keeps display queries from building an impl index.
    pub(crate) fn for_lowering(
        paths: &'a ItemPathQuery<'query, D, I>,
        resolver: &'a dyn TypePathResolver,
    ) -> Self {
        Self {
            paths,
            resolver,
            solving: None,
            shared: None,
            error: RefCell::new(None),
            profile: RefCell::default(),
        }
    }

    /// Run a body or query with temporary type storage, then release that storage together.
    ///
    /// Work inside the closure can keep `Vec<?T>` alive while more evidence arrives. Before
    /// returning, it must turn the answer into owned types or other owned facts. The closure's
    /// lifetime prevents a solver type from escaping into the saved body or an editor result.
    /// Source errors abort the operation and return after the temporary storage is dropped.
    pub fn with_solver<R>(
        &self,
        run: impl for<'s> FnOnce(Solver<'s>) -> R,
    ) -> Result<R, ReadError> {
        self.with_storage(|cx| run(Solver::new(cx)))
    }

    /// Give a standalone query the same assumptions as inference in its enclosing declaration.
    /// The table and all its types belong to this operation; return owned results from the closure.
    pub fn with_table<R>(
        &self,
        run: impl for<'s> FnOnce(InferenceTable<'s>, &'s [GenericParamRef]) -> R,
    ) -> Result<R, ReadError> {
        self.with_solver(|solver| {
            let cx = solver.interner();
            let (params, env) = match self.solving.and_then(|(_, scope)| scope.generic_owner()) {
                Some(owner) => (
                    cx.params(owner.into()),
                    cx.parameter_environment(owner.into()),
                ),
                None => (&[][..], Default::default()),
            };
            run(InferenceTable::new(solver, env), params)
        })
    }

    /// Screen extension traits using the same source-impl index as the solver. Ambiguous
    /// receivers, assumptions and compiler-provided impls still need a proof attempt.
    ///
    /// For a `Widget` receiver, a trait with only an impl for `bool` can usually be skipped.
    /// A blanket impl such as `impl<T: Display> Render for T` stays in the shortlist so
    /// the solver can check the `Display` bound.
    pub fn trait_may_apply(
        &self,
        table: &InferenceTable<'_>,
        trait_ref: TraitDefRef,
        self_types: &[Ty<'_>],
    ) -> Result<bool, ReadError> {
        let Some((context, scope)) = self.solving else {
            return Ok(true);
        };
        if table.has_trait_assumption(trait_ref) || self.trait_lang_item(trait_ref).is_some() {
            return Ok(true);
        }
        for &self_ty in self_types {
            let filter = TraitImplFilter::from(self_ty);
            if matches!(filter, TraitImplFilter::All)
                || matches!(self_ty.shape(), TyShape::Dyn(_))
                || !filter.candidates(context, trait_ref)?.is_empty()
            {
                return Ok(true);
            }
        }
        Ok(!scope.local_trait_impls(trait_ref)?.is_empty())
    }

    fn trait_lang_item(&self, id: TraitDefRef) -> Option<LangItem> {
        [
            SolverTraitLangItem::Fn,
            SolverTraitLangItem::FnMut,
            SolverTraitLangItem::FnOnce,
            SolverTraitLangItem::PointeeSized,
            SolverTraitLangItem::Sized,
            SolverTraitLangItem::MetaSized,
            SolverTraitLangItem::Tuple,
            SolverTraitLangItem::Destruct,
            SolverTraitLangItem::Future,
        ]
        .into_iter()
        .map(LangItem::Trait)
        .find(|&lang| self.lang_item(lang) == Some(DefId::Trait(id)))
    }

    /// Source-only queries need working type storage without an inference context. Both kinds
    /// of operation release their entire working graph here.
    pub(crate) fn with_storage<R>(
        &self,
        run: impl for<'s> FnOnce(SolverInterner<'s>) -> R,
    ) -> Result<R, ReadError> {
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            self.check_cancelled();
            let storage = SolverStorage::new(self);
            let result = run(storage.interner());
            self.check_cancelled();
            storage.record_profile();
            result
        }));
        match result {
            Ok(result) => Ok(result),
            Err(payload) => {
                // Only the provider holding the error can handle this abort. Other providers'
                // aborts and ordinary panics keep unwinding.
                if payload.is::<CallbackAbort>()
                    && let Some(error) = self.error.borrow_mut().take()
                {
                    return Err(error);
                }
                panic::resume_unwind(payload)
            }
        }
    }

    fn load_metadata(&self, id: DefId) -> Result<Option<DeclarationMetadata>, ReadError> {
        let Some(owner) = id.generic_owner() else {
            return Ok(None);
        };
        let items = self.paths.items();
        let Some(item) = items.semantic_item_view(owner.into())? else {
            return Ok(None);
        };
        let generics = self.paths.generics().generics(owner)?;
        let mut result = DeclarationMetadata {
            name: item.name().map(ToString::to_string).unwrap_or_default(),
            generics: generics.iter().map(|p| p.param()).collect(),
            parent_count: generics.parent_len(),
            parent: item
                .item_owner()
                .and_then(|parent| Self::parent(owner.origin(), parent)),
            lang_item: None,
            kind: DeclarationKind::Other,
        };
        match id {
            DefId::Trait(id) => {
                let Some(data) = item.trait_data() else {
                    return Ok(None);
                };
                result.kind = DeclarationKind::Trait {
                    is_auto: data.is_auto,
                    is_unsafe: data.is_unsafe,
                    associated_types: items
                        .associated_items(id.member_store(), AssociatedItemFilter::All)?
                        .filter_map(|item| match item {
                            AssocItemId::TypeAlias(alias) => Some(DefId::TypeAlias(
                                TypeAliasRef::new(id.member_store(), *alias),
                            )),
                            _ => None,
                        })
                        .collect(),
                };
                result.lang_item = self.trait_lang_item(id);
            }
            DefId::Impl(_) => {
                let Some(data) = item.impl_data() else {
                    return Ok(None);
                };
                result.kind = DeclarationKind::Impl {
                    polarity: data.polarity,
                };
            }
            DefId::TypeAlias(id) => {
                let Some(data) = item.type_alias_data() else {
                    return Ok(None);
                };
                result.kind = DeclarationKind::Alias {
                    has_value: data.signature.aliased_ty().is_some(),
                };
                let lang = LangItem::Projection(SolverProjectionLangItem::FutureOutput);
                if self.lang_item(lang) == Some(DefId::TypeAlias(id)) {
                    result.lang_item = Some(lang);
                }
            }
            DefId::Adt(id) => result.kind = DeclarationKind::Adt(AdtDef::new(id)),
            // An opaque occurrence inherits its owner's generics, but querying its bounds is
            // what checks the occurrence itself. No signature walk is needed for metadata.
            DefId::Opaque(_) => {
                result.parent = Some(owner.into());
            }
            DefId::Function(_) | DefId::Constructor(_) | DefId::Const(_) | DefId::Static(_) => {}
            DefId::Closure(_) | DefId::AsyncCoroutine(_) | DefId::Unavailable => unreachable!(),
        }
        Ok(Some(result))
    }

    /// Prepare lowered predicates or type bounds for solver callbacks, then intern the list.
    fn solver_clauses<'s>(
        &self,
        cx: SolverInterner<'s>,
        mut clauses: Vec<Clause<'s>>,
    ) -> List<'s, Clause<'s>> {
        // PointeeSized is a tautology in compiler IR, not a source impl to prove. Keep it out of
        // both requirements and associated-type promises before handing clauses to the solver.
        let pointee_sized = self.lang_item(LangItem::Trait(SolverTraitLangItem::PointeeSized));
        clauses.retain(|clause| {
            !matches!(
                clause.kind().skip_binder(),
                ClauseKind::Trait(tr) if Some(tr.trait_ref.def_id) == pointee_sized
            )
        });
        List::new(cx, &clauses)
    }

    /// Read an owned cache entry and release the lock before the caller imports its types.
    /// Import and lowering can request another declaration, which needs to lock the cache again.
    fn cached<T>(&self, read: impl FnOnce(&StoredDeclarations) -> Option<T>) -> Option<T> {
        let value = self.shared.and_then(|shared| {
            read(
                &shared
                    .entries
                    .lock()
                    .expect("declaration cache lock should not be poisoned"),
            )
        });
        if value.is_some() {
            self.profile.borrow_mut().shared_declaration_hits += 1;
        }
        value
    }

    fn cache(&self, write: impl FnOnce(&mut StoredDeclarations)) {
        if let Some(shared) = self.shared {
            write(
                &mut shared
                    .entries
                    .lock()
                    .expect("declaration cache lock should not be poisoned"),
            );
        }
    }

    /// Run a declaration read unless the operation was cancelled. A failed read must exit
    /// immediately, since the solver can interpret an absent declaration as valid input.
    fn load<T>(&self, read: impl FnOnce() -> Result<Option<T>, ReadError>) -> Option<T> {
        self.check_cancelled();
        self.profile.borrow_mut().declaration_loads += 1;
        match read() {
            Ok(value) => value,
            Err(error) => self.abort(error),
        }
    }

    fn check_cancelled(&self) {
        if let Some((context, _)) = self.solving
            && let Err(cancelled) = context.check_cancelled("solver declarations")
        {
            self.abort(cancelled.into());
        }
    }

    /// Solver callbacks have no error return. Unwind to `with_storage` so it can return the
    /// typed error immediately. `resume_unwind` skips the panic hook for this controlled exit.
    fn abort(&self, error: ReadError) -> ! {
        *self.error.borrow_mut() = Some(error);
        panic::resume_unwind(Box::new(CallbackAbort))
    }

    fn parent(origin: DefMapRef, owner: ItemOwner) -> Option<DefId> {
        match owner {
            ItemOwner::Trait(id) => Some(DefId::Trait(TraitDefRef { origin, id })),
            ItemOwner::Impl(id) => Some(DefId::Impl(ImplRef { origin, id })),
            ItemOwner::Module(_) => None,
        }
    }
}

impl<'query, D, I> DeclarationProvider for SemanticDeclarations<'_, 'query, D, I>
where
    D: DefMapSource,
    I: SemanticItemSource<'query>,
{
    fn metadata(&self, id: DefId) -> Option<Arc<DeclarationMetadata>> {
        if let Some(data) = self.cached(|cache| cache.metadata.get(&id).cloned()) {
            return Some(data);
        }
        let data = Arc::new(self.load(|| self.load_metadata(id))?);
        self.cache(|cache| {
            cache.metadata.insert(id, data.clone());
        });
        Some(data)
    }

    fn associated_type_definition_for_impl(
        &self,
        impl_ref: ImplRef,
        trait_alias: TypeAliasRef,
    ) -> Option<TypeAliasRef> {
        self.load(|| {
            self.paths
                .items()
                .associated_type_definition_for_impl(impl_ref, trait_alias)
        })
    }

    fn impl_header<'s>(&self, cx: SolverInterner<'s>, id: ImplRef) -> Option<ImplHeader<'s>> {
        if let Some(data) = self.cached(|cache| cache.impl_headers.get(&id).cloned()) {
            let params = cx.params(DefId::Impl(id));
            return Some(ImplHeader {
                owner: id,
                self_ty: cx.lower_ty(&data.self_ty, params),
                trait_ref: data.trait_ref.as_ref().map(|tr| TraitApplication {
                    def: tr.def,
                    args: cx.lower_args(&tr.args, params),
                }),
            });
        }
        let data =
            self.load(|| TypeLoweringQuery::new(self.paths, &self.resolver).impl_header(cx, id))?;
        if self.shared.is_some() && !cx.has_unavailable() {
            let stored = Arc::new(data.raise(cx));
            self.cache(|cache| {
                cache.impl_headers.insert(id, stored);
            });
        }
        Some(data)
    }

    fn callable_signature<'s>(
        &self,
        cx: SolverInterner<'s>,
        id: FnDefRef,
    ) -> Option<CallableSignature<'s>> {
        if let Some(data) = self.cached(|cache| cache.signatures.get(&id).cloned()) {
            let params = cx.params(id.into());
            return Some(CallableSignature {
                params: List::new(
                    cx,
                    &data
                        .params
                        .iter()
                        .map(|ty| cx.lower_ty(ty, params))
                        .collect::<Vec<_>>(),
                ),
                call_return: cx.lower_ty(&data.call_return, params),
                async_output: data
                    .async_output
                    .as_deref()
                    .map(|ty| cx.lower_ty(ty, params)),
                qualifiers: data.qualifiers,
            });
        }
        let lowering = TypeLoweringQuery::new(self.paths, &self.resolver);
        let data = self.load(|| match id {
            FnDefRef::Function(function) => lowering.function(cx, function),
            FnDefRef::Constructor(constructor) => lowering.constructor(cx, constructor),
        })?;
        if self.shared.is_some() && !cx.has_unavailable() {
            let stored = Arc::new(data.raise(cx));
            self.cache(|cache| {
                cache.signatures.insert(id, stored);
            });
        }
        Some(data)
    }

    fn predicates<'s>(&self, cx: SolverInterner<'s>, id: DefId) -> Option<List<'s, Clause<'s>>> {
        if let Some(data) = self.cached(|cache| cache.predicates.get(&id).cloned()) {
            let params = cx.params(id);
            return Some(List::new(
                cx,
                &data
                    .iter()
                    .map(|clause| cx.lower_clause(clause, params))
                    .collect::<Vec<_>>(),
            ));
        }
        let owner = id.generic_owner()?;
        let clauses =
            self.load(|| TypeLoweringQuery::new(self.paths, &self.resolver).predicates(cx, owner))?;
        let clauses = self.solver_clauses(cx, clauses);
        if self.shared.is_some() && !cx.has_unavailable() {
            let stored = clauses
                .iter()
                .map(|clause| cx.raise_clause(clause))
                .collect();
            self.cache(|cache| {
                cache.predicates.insert(id, stored);
            });
        }
        Some(clauses)
    }

    fn bounds<'s>(&self, cx: SolverInterner<'s>, id: DefId) -> Option<List<'s, Clause<'s>>> {
        if let Some(data) = self.cached(|cache| cache.bounds.get(&id).cloned()) {
            let params = cx.params(id);
            return Some(List::new(
                cx,
                &data
                    .iter()
                    .map(|clause| cx.lower_clause(clause, params))
                    .collect::<Vec<_>>(),
            ));
        }
        let clauses = self.load(|| {
            let lowering = TypeLoweringQuery::new(self.paths, &self.resolver);
            let mut clauses = Vec::new();
            match id {
                DefId::TypeAlias(alias) => {
                    let Some(data) = self.paths.items().type_alias_data(alias)? else {
                        return Ok(None);
                    };
                    if matches!(data.owner, ItemOwner::Trait(_)) {
                        let owner = GenericDefRef::TypeAlias(alias);
                        let Some(context) = self
                            .paths
                            .items()
                            .type_path_context_for_generic_def(owner)?
                        else {
                            return Ok(None);
                        };
                        let params = cx.params(id);
                        let subject = cx.projection(ProjectionTy {
                            associated_ty: alias,
                            args: InferenceSubstitution::identity(cx, params.iter().copied())
                                .args_for(cx, params.iter().copied()),
                        });
                        let mut lower = lowering.session(
                            cx,
                            TypeLoweringEnv::new(owner, TypeLoweringAnchor::Context(context)),
                        )?;
                        for bound in data.signature.bounds() {
                            if let Some(ty) = bound.required_trait_ty()
                                && let Some(bound) = lower.lower_trait_ref(ty, subject)?
                            {
                                clauses.extend(bound.clauses(cx));
                            }
                        }
                    }
                }
                DefId::Opaque(opaque) => {
                    let bounds = lowering.opaque_bounds_for_owner(cx, opaque.owner)?;
                    let Some((ty, bounds)) = bounds
                        .iter()
                        .find(|(candidate, _)| candidate.opaque == opaque)
                    else {
                        return Ok(None);
                    };
                    clauses.extend(bounds.iter().flat_map(|bound| bound.clauses(cx)));
                    // The generated future is sized. The callable traits require this fact
                    // when a function item is passed as a value.
                    if opaque.id == OpaqueTyId::ASYNC_RETURN
                        && let Some(DefId::Trait(def)) =
                            self.lang_item(LangItem::Trait(SolverTraitLangItem::Sized))
                    {
                        clauses.push(
                            TraitApplication {
                                def,
                                args: List::new(cx, &[cx.opaque(*ty).into()]),
                            }
                            .clause(cx),
                        );
                    }
                }
                _ => {
                    // No bounds is a valid answer for other declarations, but a missing
                    // declaration must still make this callback unavailable.
                    if matches!(cx.metadata(id).kind, DeclarationKind::Unavailable) {
                        return Ok(None);
                    }
                }
            }
            Ok(Some(clauses))
        })?;
        let clauses = self.solver_clauses(cx, clauses);
        if self.shared.is_some() && !cx.has_unavailable() {
            let stored = clauses
                .iter()
                .map(|clause| cx.raise_clause(clause))
                .collect();
            self.cache(|cache| {
                cache.bounds.insert(id, stored);
            });
        }
        Some(clauses)
    }

    fn alias_value<'s>(&self, cx: SolverInterner<'s>, id: TypeAliasRef) -> Option<Ty<'s>> {
        if let Some(data) = self.cached(|cache| cache.alias_values.get(&id).cloned()) {
            return Some(cx.lower_ty(&data, cx.params(DefId::TypeAlias(id))));
        }
        // An associated declaration without a default names a projection, but does not supply
        // a value for type_of. Keep that distinct from lowering the alias's name in source code.
        if !matches!(
            cx.metadata(DefId::TypeAlias(id)).kind,
            DeclarationKind::Alias { has_value: true }
        ) {
            return None;
        }
        let ty =
            self.load(|| TypeLoweringQuery::new(self.paths, &self.resolver).type_alias_ty(cx, id))?;
        if self.shared.is_some() && !cx.has_unavailable() {
            let stored = Arc::new(cx.raise_ty(ty).unwrap_or(crate::Ty::Unknown));
            self.cache(|cache| {
                cache.alias_values.insert(id, stored);
            });
        }
        Some(ty)
    }

    fn field_tys<'s>(&self, cx: SolverInterner<'s>, id: TypeDefRef) -> Option<List<'s, Ty<'s>>> {
        if let Some(data) = self.cached(|cache| cache.fields.get(&id).cloned()) {
            let params = cx.params(DefId::Adt(id));
            return Some(List::new(
                cx,
                &data
                    .iter()
                    .map(|ty| cx.lower_ty(ty, params))
                    .collect::<Vec<_>>(),
            ));
        }
        let fields = self.load(|| {
            let items = self.paths.items();
            let Some(store) = items.semantic_item_view(id.into())? else {
                return Ok(None);
            };
            let (module, fields) = match id.id {
                TypeDefId::Struct(_) => {
                    let Some(data) = store.struct_data() else {
                        return Ok(None);
                    };
                    (data.owner, data.fields.fields().iter().collect::<Vec<_>>())
                }
                TypeDefId::Enum(_) => {
                    let Some(data) = store.enum_data() else {
                        return Ok(None);
                    };
                    (
                        data.owner,
                        data.variants
                            .iter()
                            .flat_map(|v| v.fields.fields())
                            .collect(),
                    )
                }
                TypeDefId::Union(_) => {
                    let Some(data) = store.union_data() else {
                        return Ok(None);
                    };
                    (data.owner, data.fields.iter().collect())
                }
            };
            let lowering = TypeLoweringQuery::new(self.paths, &self.resolver);
            let mut lower = lowering.session(
                cx,
                TypeLoweringEnv::new(
                    id.into(),
                    TypeLoweringAnchor::Context(TypePathContext::module(module)),
                ),
            )?;
            fields
                .into_iter()
                .map(|field| lower.lower_type_ref(field.ty.field_type_for_inference()))
                .collect::<Result<Vec<_>, _>>()
                .map(Some)
        })?;
        let fields = List::new(cx, &fields);
        // Rustc accepts error types during recovery. Report unknown fields before caching
        // or solving them, so `struct Holder(Missing);` cannot prove `Holder: Send`.
        if fields.iter().any(Ty::has_unknown) {
            cx.unavailable("incomplete ADT fields");
        }
        if self.shared.is_some() && !cx.has_unavailable() {
            let stored = fields
                .iter()
                .map(|ty| cx.raise_ty(ty).unwrap_or(crate::Ty::Unknown))
                .collect();
            self.cache(|cache| {
                cache.fields.insert(id, stored);
            });
        }
        Some(fields)
    }

    fn impls(&self, trait_id: TraitDefRef, filter: TraitImplFilter) -> Option<Vec<ImplRef>> {
        // Reject unrelated outer shapes before lowering impl headers. For example, a reference
        // impl cannot apply to Vec<T>, so there is no need to read its referent or predicates.
        let (context, scope) = self.solving?;
        let mut impls = match filter.candidates(context, trait_id) {
            Ok(impls) => impls,
            Err(error) => self.abort(error),
        };
        // Keep the index's ordered set while merging the local overlay. For this one trait,
        // projecting to ImplRef preserves uniqueness and needs no second set.
        match scope.local_trait_impls(trait_id) {
            Ok(local) => impls.extend(local),
            Err(error) => self.abort(error),
        }
        Some(
            impls
                .into_iter()
                .map(|candidate| candidate.impl_ref)
                .collect(),
        )
    }

    fn lang_item(&self, item: LangItem) -> Option<DefId> {
        let (context, _) = self.solving?;
        let lookup = context.item_lookup();
        let source = match item {
            LangItem::DerefTarget => {
                return lookup
                    .lang_type_alias(ItemLangItem::DerefTarget)
                    .map(DefId::TypeAlias);
            }
            LangItem::FnOnceOutput => {
                return lookup
                    .lang_type_alias(ItemLangItem::FnOnceOutput)
                    .map(DefId::TypeAlias);
            }
            LangItem::Projection(SolverProjectionLangItem::FutureOutput) => {
                return lookup
                    .lang_type_alias(ItemLangItem::FutureOutput)
                    .map(DefId::TypeAlias);
            }
            LangItem::Deref => ItemLangItem::Deref,
            LangItem::DerefMut => ItemLangItem::DerefMut,
            LangItem::Trait(SolverTraitLangItem::Sized) => ItemLangItem::Sized,
            LangItem::Trait(SolverTraitLangItem::MetaSized) => ItemLangItem::MetaSized,
            LangItem::Trait(SolverTraitLangItem::Tuple) => ItemLangItem::Tuple,
            LangItem::Trait(SolverTraitLangItem::Destruct) => ItemLangItem::Destruct,
            LangItem::Trait(SolverTraitLangItem::Fn) => ItemLangItem::Fn,
            LangItem::Trait(SolverTraitLangItem::FnMut) => ItemLangItem::FnMut,
            LangItem::Trait(SolverTraitLangItem::FnOnce) => ItemLangItem::FnOnce,
            LangItem::Trait(SolverTraitLangItem::Future) => ItemLangItem::Future,
            LangItem::Trait(SolverTraitLangItem::PointeeSized) => ItemLangItem::PointeeSized,
            _ => return None,
        };
        lookup.lang_trait(source).map(DefId::Trait)
    }

    fn check_cancelled(&self) {
        SemanticDeclarations::check_cancelled(self);
    }
}

// Keep the error with the provider so the callback exit needs no bounds on the source error.
struct CallbackAbort;
