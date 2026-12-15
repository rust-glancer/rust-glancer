//! Composite projection from declarations and paths into indexed types.
//!
//! Type inference owns a much larger vocabulary than editor features need. `IndexedType` keeps
//! that compiler representation behind the view boundary while still supporting the concrete
//! operations used by hover, navigation, completion, and inlay hints.

mod expression;
pub mod locals;

use std::fmt;

use anyhow::Context as _;
use rg_ir_model::{
    BodyRef, DefMapRef, EnumVariantRef, FieldRef, ModuleRef, Path, PrimitiveTy, ScopeId,
    SemanticItemRef, TypeDefRef,
    identity::{DeclarationRef, ExprRef},
};
use rg_item_tree::{LangItem, TraitBoundModifier, TypeBound, TypeRef};
use rg_semantic_ir::{ItemStoreQuery, TypePathContext, TypePathResolution};
use rg_std::{ExpectedUnique, UniqueVec};
use rg_ty::{
    AdtTy, AliasTy, ConstValue, GenericArg, Ty,
    lookup::ItemPathQuery,
    lowering::{TypeLoweringAnchor, TypeLoweringEnv, TypeLoweringQuery, TypePathResolver},
    signature::SemanticSignatureQuery,
};

pub use self::expression::{ExpectedCallResult, IndexedCallArguments};
use crate::{
    IndexedViewDb,
    body::BodyResolutionView,
    source::{IndexedSignatureTypeScope, IndexedTypePath, IndexedTypePathScope},
    ty::locals::BodyView,
};

/// An inferred type carried across the compiler-to-editor boundary.
///
/// The wrapped type is intentionally opaque. Editor features should ask a view to render it,
/// inspect the small set of stable properties exposed here, or feed it back into another view
/// query. This avoids coupling analysis workflows to solver-only variants and substitutions.
#[derive(Clone, PartialEq, Eq)]
pub struct IndexedType(Ty);

impl fmt::Debug for IndexedType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("IndexedType(..)")
    }
}

impl IndexedType {
    pub(crate) fn new(ty: Ty) -> Self {
        Self(ty)
    }

    pub(crate) fn raw(&self) -> &Ty {
        &self.0
    }

    /// Whether this type can serve as evidence for a match. For example, two
    /// `[u8; _]` types can have different lengths once inference fills them in.
    pub fn is_known(&self) -> bool {
        !self.0.has_unknown_type_or_const() && !self.0.has_projection()
    }

    pub fn is_unit(&self) -> bool {
        matches!(self.raw(), Ty::Unit)
    }

    /// The nominal definition of a value type, without peeling references.
    pub fn adt_def(&self) -> Option<TypeDefRef> {
        match self.raw() {
            Ty::Adt(adt) => Some(adt.def),
            _ => None,
        }
    }

    /// Check the constructor's owner and any generic arguments fixed by its qualifier.
    ///
    /// For an expected `Flag<u8>`, `Flag::Set` can take `u8` from the context.
    /// `Flag::<u16>::Set` and `WordFlag::Set` with `type WordFlag = Flag<u16>`
    /// already fix the argument to `u16`.
    pub fn matches_constructor(&self, declaration: &Self, qualifier: Option<&Self>) -> bool {
        let (Ty::Adt(expected), Ty::Adt(candidate)) = (self.raw(), declaration.raw()) else {
            return false;
        };
        if expected.def != candidate.def {
            return false;
        }
        let Some(qualifier) = qualifier else {
            return true;
        };
        let Ty::Adt(qualifier) = qualifier.raw() else {
            return false;
        };
        if qualifier.def != expected.def {
            return false;
        }

        match (qualifier.args.as_slice(), expected.args.as_slice()) {
            ([], _) => true,
            (args, expected) if args.len() == expected.len() => {
                args.iter().zip(expected).all(|(arg, expected)| match arg {
                    GenericArg::Type(ty) if matches!(ty.as_ref(), Ty::Unknown) => true,
                    GenericArg::Const(ConstValue::Unknown) => true,
                    _ => arg == expected,
                })
            }
            _ => false,
        }
    }

    /// Return the primitive kind when this is exactly a primitive type.
    pub fn primitive(&self) -> Option<PrimitiveTy> {
        match self.raw() {
            Ty::Primitive(primitive) => Some(*primitive),
            _ => None,
        }
    }

    /// Whether displaying this type after a method-chain segment would only add noise.
    pub fn is_unit_or_never(&self) -> bool {
        matches!(self.raw(), Ty::Unit | Ty::Never)
    }

    /// Iterate nominal definitions represented by this type after peeling references.
    pub fn nominal_type_defs(&self) -> impl Iterator<Item = TypeDefRef> + '_ {
        self.raw()
            .reference_chain()
            .filter_map(|candidate| candidate.as_adts().first().map(|ty| ty.def))
    }

    /// Return the nominal definition only when reference peeling identifies exactly one.
    ///
    /// `Widget`, `&Widget`, and `&&Widget` all identify `Widget`. A type with no nominal candidate
    /// or with more than one candidate stays non-unique so callers cannot silently choose one.
    pub fn unique_nominal_type_def(&self) -> ExpectedUnique<TypeDefRef> {
        let mut result = ExpectedUnique::new();
        for type_def in self.nominal_type_defs() {
            result.push(type_def);
        }
        result
    }

    /// Return the declarations named by this type, including its generic arguments.
    ///
    /// For `Wrapper<User>`, this returns `Wrapper` and `User`. For `&dyn Service<User>`,
    /// it returns `Service` and `User`. References do not hide the types inside them.
    pub fn contained_type_declarations(&self) -> UniqueVec<DeclarationRef> {
        let mut declarations = UniqueVec::new();
        Self::collect_type_declarations(self.raw(), &mut declarations);
        declarations
    }

    fn collect_type_declarations(ty: &Ty, declarations: &mut UniqueVec<DeclarationRef>) {
        match ty {
            Ty::Adt(adt) => {
                declarations.push(adt.def.into());
                Self::collect_type_arg_declarations(&adt.args, declarations);
            }
            Ty::Tuple(fields) => {
                for field in fields {
                    Self::collect_type_declarations(field, declarations);
                }
            }
            Ty::Array { inner, .. }
            | Ty::Slice(inner)
            | Ty::Reference { inner, .. }
            | Ty::RawPointer { inner, .. } => Self::collect_type_declarations(inner, declarations),
            Ty::FnPointer { params, ret } => {
                for param in params {
                    Self::collect_type_declarations(param, declarations);
                }
                Self::collect_type_declarations(ret, declarations);
            }
            Ty::Alias(AliasTy::Projection(alias)) => {
                Self::collect_type_arg_declarations(&alias.args, declarations)
            }
            Ty::Alias(AliasTy::Opaque(alias)) => {
                Self::collect_type_arg_declarations(&alias.args, declarations)
            }
            Ty::Closure(closure) => {
                for param in &closure.params {
                    Self::collect_type_declarations(param, declarations);
                }
                Self::collect_type_declarations(&closure.ret, declarations);
            }
            Ty::AsyncCoroutine(coroutine) => {
                Self::collect_type_declarations(&coroutine.output, declarations);
            }
            Ty::FnDef(function) => {
                Self::collect_type_arg_declarations(&function.args, declarations)
            }
            Ty::Dyn(object) => {
                declarations.push(object.def.into());
                for ty in object.types() {
                    Self::collect_type_declarations(ty, declarations);
                }
            }
            Ty::Unit | Ty::Never | Ty::Primitive(_) | Ty::Param(_) | Ty::Unknown => {}
        }
    }

    fn collect_type_arg_declarations(
        args: &[GenericArg],
        declarations: &mut UniqueVec<DeclarationRef>,
    ) {
        for arg in args {
            if let GenericArg::Type(ty) = arg {
                Self::collect_type_declarations(ty, declarations);
            }
        }
    }
}

/// Projects indexed declarations and body facts into opaque editor-facing types.
pub struct TyView<'a, 'db> {
    db: &'a IndexedViewDb<'db>,
}

impl<'a, 'db> TyView<'a, 'db> {
    pub fn new(db: &'a IndexedViewDb<'db>) -> Self {
        Self { db }
    }

    /// A function item's own type does not include its parameter and return types.
    /// Likewise, a trait has bounds on `Self`, even though the trait is not a value.
    pub fn signature_type_declarations(
        &self,
        item: SemanticItemRef,
    ) -> anyhow::Result<UniqueVec<DeclarationRef>> {
        let collect = |resolver: &dyn TypePathResolver| {
            let signatures = SemanticSignatureQuery::with_resolver(self.db, self.db, resolver);
            let mut types = UniqueVec::new();
            let bounds = signatures.trait_bounds(item.into())?;
            let mut is_async = false;
            let mut include_sized = false;
            if let SemanticItemRef::Function(function) = item
                && let Some(signature) = signatures.function(function)?
                && let Some(data) = ItemStoreQuery::new(self.db).function_data(function)?
            {
                for param in &signature.params {
                    IndexedType::collect_type_declarations(param, &mut types);
                }
                // The written output remains useful even without a sysroot or a Future trait.
                IndexedType::collect_type_declarations(signature.body_output(), &mut types);
                is_async = signature.qualifiers.is_async;

                let results = data.signature.return_impl_traits();
                if !results.is_empty() {
                    for bound in signatures.return_type_bounds(function)? {
                        types.push(bound.application.def.into());
                        IndexedType::collect_type_arg_declarations(
                            &bound.application.args,
                            &mut types,
                        );
                        for binding in bound.associated_types {
                            IndexedType::collect_type_declarations(&binding.ty, &mut types);
                        }
                    }
                }
                // A generated future is sized. Written `impl Trait` types can opt out with `?Sized`.
                let relaxed = |bound: &TypeBound| {
                    matches!(
                        bound,
                        TypeBound::Trait {
                            modifier: TraitBoundModifier::Maybe,
                            ..
                        }
                    )
                };
                include_sized = is_async
                    || results
                        .into_iter()
                        .chain(data.signature.argument_impl_traits())
                        .any(|bounds| !bounds.iter().any(relaxed));
            }
            if bounds.is_empty() && !include_sized {
                return Ok(Some(types));
            }
            let lookup = self.db.item_lookup_query(item.origin().origin_crate())?;
            let sized = lookup.lang_trait(LangItem::Sized);
            // Keep Sized out of the list for ordinary named type parameters.
            for bound in bounds {
                if Some(bound) != sized {
                    types.push(bound.into());
                }
            }
            if is_async && let Some(future) = lookup.lang_trait(LangItem::Future) {
                types.push(future.into());
            }
            if include_sized && let Some(sized) = sized {
                types.push(sized.into());
            }
            Ok(Some(types))
        };
        let types = match item.origin() {
            DefMapRef::Body(body) => {
                BodyResolutionView::new(self.db).with_type_resolver(body, collect)?
            }
            DefMapRef::Crate(_) => collect(&ItemPathQuery::new(self.db, self.db))?,
        };
        Ok(types.unwrap_or_default())
    }

    /// Return the resolved body type for an expression.
    pub fn ty_for_expr(&self, expr: ExprRef) -> anyhow::Result<Option<IndexedType>> {
        self.body_view().expr_ty(expr.body_ir(), expr.expr_id())
    }

    /// Return the field type projected from its receiver, before coercion at the use site.
    pub fn ty_for_field_access(
        &self,
        expr: ExprRef,
        field: FieldRef,
    ) -> anyhow::Result<Option<IndexedType>> {
        Ok(BodyResolutionView::new(self.db)
            .field_access_ty(expr, field)?
            .map(IndexedType::new))
    }

    /// Project a declaration into its type when that question is meaningful.
    pub fn ty_for_declaration(
        &self,
        declaration: DeclarationRef,
    ) -> anyhow::Result<Option<IndexedType>> {
        let ty = match declaration {
            DeclarationRef::Module(_) => Ok(None),
            DeclarationRef::LocalDef(local_def) => {
                let Some(SemanticItemRef::TypeDef(ty)) = ItemStoreQuery::new(self.db)
                    .semantic_item_for_local_def(local_def)
                    .context("look up local definition item")?
                else {
                    return Ok(None);
                };
                Ok(Some(Ty::adt(AdtTy::bare(ty))))
            }
            DeclarationRef::Item(SemanticItemRef::TypeDef(ty)) => {
                Ok(Some(Ty::adt(AdtTy::bare(ty))))
            }
            DeclarationRef::Item(
                SemanticItemRef::Trait(_)
                | SemanticItemRef::Impl(_)
                | SemanticItemRef::Function(_)
                | SemanticItemRef::TypeAlias(_)
                | SemanticItemRef::Const(_)
                | SemanticItemRef::Static(_),
            ) => Ok(None),
            DeclarationRef::Field(field) => self.ty_for_field(field),
            DeclarationRef::EnumVariant(variant) => self.ty_for_enum_variant(variant),
            DeclarationRef::BodyBinding(binding) => {
                return self.body_view().binding_ty(binding);
            }
        }
        .context("project declaration type")?;
        Ok(ty.map(IndexedType::new))
    }

    /// Resolve a signature type path into an indexed type.
    #[rg_std::cancelable("type path resolution", token = self.db)]
    pub fn ty_for_type_path(
        &self,
        context: TypePathContext,
        path: &Path,
    ) -> anyhow::Result<IndexedType> {
        let resolution = ItemPathQuery::new(self.db, self.db)
            .resolve_type_path(context, path)
            .context("resolve signature type path")?;
        if matches!(resolution, TypePathResolution::Unknown)
            && let Some(primitive) = path.single_name().and_then(PrimitiveTy::from_name)
        {
            return Ok(IndexedType::new(Ty::Primitive(primitive)));
        }

        Ok(IndexedType::new(
            self.type_path_resolution_to_ty(resolution)?,
        ))
    }

    /// Resolve a type path from a module scope with no declaration-owned generics.
    pub fn ty_for_module_type_path(
        &self,
        module: ModuleRef,
        path: &Path,
    ) -> anyhow::Result<IndexedType> {
        self.ty_for_type_path(TypePathContext::module(module), path)
    }

    /// Resolve a type path from either signature or body source.
    pub fn ty_for_indexed_type_path(
        &self,
        type_path: &IndexedTypePath,
    ) -> anyhow::Result<IndexedType> {
        if let Some(type_ref) = type_path.type_ref() {
            let ty = match type_path.scope() {
                IndexedTypePathScope::Signature(scope) => {
                    self.ty_for_signature_type_ref(scope, type_ref)?
                }
                IndexedTypePathScope::Body(scope) => BodyResolutionView::new(self.db)
                    .type_ref_ty(scope.body_ir(), scope.scope_id(), type_ref)?
                    .unwrap_or(Ty::Unknown),
            };
            return Ok(IndexedType::new(ty));
        }

        match type_path.scope() {
            IndexedTypePathScope::Signature(scope) => {
                self.ty_for_type_path(scope.context(), type_path.path())
            }
            IndexedTypePathScope::Body(scope) => {
                self.ty_for_body_type_path(scope.body_ir(), scope.scope_id(), type_path.path())
            }
        }
    }

    /// Lower the complete type spelling from an item signature in its declaration scope.
    fn ty_for_signature_type_ref(
        &self,
        scope: IndexedSignatureTypeScope,
        type_ref: &TypeRef,
    ) -> anyhow::Result<Ty> {
        let item_paths = ItemPathQuery::new(self.db, self.db);
        TypeLoweringQuery::new(&item_paths, &item_paths)
            .lower(
                type_ref,
                TypeLoweringEnv::new(
                    scope.generic_owner(),
                    TypeLoweringAnchor::Context(scope.context()),
                ),
            )
            .context("lower signature type reference")
    }

    /// Resolve a body type path into an indexed type.
    #[rg_std::cancelable("type path resolution", token = self.db)]
    pub fn ty_for_body_type_path(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        path: &Path,
    ) -> anyhow::Result<IndexedType> {
        let resolution = BodyResolutionView::new(self.db)
            .type_path_resolution(body_ref, scope, path)
            .context("resolve body type path")?
            .unwrap_or(TypePathResolution::Unknown);
        if matches!(resolution, TypePathResolution::Unknown)
            && let Some(primitive) = path.single_name().and_then(PrimitiveTy::from_name)
        {
            return Ok(IndexedType::new(Ty::Primitive(primitive)));
        }

        Ok(IndexedType::new(
            self.type_path_resolution_to_ty(resolution)?,
        ))
    }

    /// Resolve a body value path into its expression type.
    pub fn ty_for_body_value_path(
        &self,
        body_ref: BodyRef,
        scope: ScopeId,
        path: &Path,
    ) -> anyhow::Result<IndexedType> {
        // Value-path type queries should use the same Body IR resolver as the main body pass, so
        // enum variants and associated functions agree between snapshots and cursor queries.
        Ok(IndexedType::new(
            BodyResolutionView::new(self.db)
                .nonlocal_value_path_ty(body_ref, scope, path)
                .context("resolve body value path type")?,
        ))
    }

    /// Resolve the declared type of a field.
    fn ty_for_field(&self, field: FieldRef) -> anyhow::Result<Option<Ty>> {
        if let DefMapRef::Body(body_ref) = field.owner.origin {
            return BodyResolutionView::new(self.db).declared_field_ty(body_ref, field);
        }
        SemanticSignatureQuery::new(self.db, self.db)
            .field_ty(field)
            .map_err(Into::into)
    }

    /// Return the owning enum type for an enum variant constructor.
    fn ty_for_enum_variant(&self, variant: EnumVariantRef) -> anyhow::Result<Option<Ty>> {
        let Some(data) = ItemStoreQuery::new(self.db)
            .enum_variant_data(variant)
            .context("look up enum variant data")?
        else {
            return Ok(None);
        };
        Ok(Some(Ty::adt(AdtTy::bare(data.owner))))
    }

    /// Convert a type-path result to `Ty`, lowering transparent aliases through their declaration.
    fn type_path_resolution_to_ty(&self, resolution: TypePathResolution) -> anyhow::Result<Ty> {
        if let TypePathResolution::TypeAlias(alias) = resolution {
            return Ok(SemanticSignatureQuery::new(self.db, self.db)
                .type_alias_ty(alias)
                .context("lower transparent type alias")?
                .unwrap_or(Ty::Unknown));
        }

        Ok(Ty::from_type_path_resolution(resolution, Vec::new()).unwrap_or(Ty::Unknown))
    }

    /// Open the body-local type view.
    fn body_view(&self) -> BodyView<'a, 'db> {
        BodyView::new(self.db)
    }
}
