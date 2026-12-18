//! Interpret source shapes directly in working storage, including inference and opaque identities.

use rg_def_map::DefMapSource;
use rg_ir_model::{GenericParamRef, OpaqueTyId, OpaqueTyRef, TypeParamRef};
use rg_item_tree::{ConstExpr, LangItem, TypeBound, TypeRef};
use rg_semantic_ir::{FunctionSignature, GenericParamSource, SemanticItemSource};
use rg_source::ReadError;
use rustc_type_ir as ir;

use super::{ImplTraitMode, MAX_TYPE_LOWERING_DEPTH, TypeLoweringSession, TypePathResolver};
use crate::{
    PrimitiveTy, UnsignedIntTy,
    solver::{
        AssocTypeBinding, DynAssocTypeBinding, InferenceTable, List, OpaqueTy, ProjectionTy,
        Region, TraitApplication, TraitRefLowering, Ty,
    },
};

impl<'s, 'lower, 'query, D, I, R> TypeLoweringSession<'s, 'lower, 'query, D, I, R>
where
    D: DefMapSource,
    I: SemanticItemSource<'query>,
    R: TypePathResolver,
{
    /// Lower a source type, treating `impl Trait` as an opaque type occurrence.
    pub fn lower_type_ref(&mut self, ty: &TypeRef) -> Result<Ty<'s>, ReadError> {
        self.lower_type_ref_with_mode(ty, ImplTraitMode::Opaque, None)
    }

    pub(crate) fn lower_function_output(
        &mut self,
        signature: &FunctionSignature,
    ) -> Result<Ty<'s>, ReadError> {
        Ok(signature
            .ret_ty()
            .map(|ty| self.lower_type_ref(ty))
            .transpose()?
            .unwrap_or_else(|| self.cx.unit()))
    }

    pub(crate) fn async_future(&self) -> Result<OpaqueTy<'s>, ReadError> {
        // `async fn f() -> impl Debug` has distinct opaques for the future and its output.
        self.opaque(OpaqueTyId::ASYNC_RETURN)
    }

    /// Read compiler identities only when a query needs the generated future's bounds.
    pub(crate) fn record_async_future_bounds(&mut self, output: Ty<'s>) -> Result<(), ReadError> {
        let opaque = self.async_future()?;
        let mut bounds = Vec::new();
        if let Some(lookup) = self
            .item_paths
            .items()
            .item_lookup_for_crate(self.owner.origin().origin_crate())?
            && let Some(def) = lookup.lang_trait(LangItem::Future)
            && let Some(associated_ty) = lookup.lang_type_alias(LangItem::FutureOutput)
        {
            let args = List::new(self.cx, &[self.cx.opaque(opaque).into()]);
            bounds.push(TraitRefLowering {
                application: TraitApplication { def, args },
                associated_types: vec![AssocTypeBinding {
                    projection: ProjectionTy {
                        associated_ty,
                        args,
                    },
                    ty: output,
                }],
            });
        }
        self.opaque_bounds.push((opaque, bounds));
        Ok(())
    }

    /// A written `_` creates a real variable in the caller's table. Missing or unsupported
    /// syntax remains an error type: it must not silently become a fresh inference question.
    pub fn lower_type_ref_with_inference(
        &mut self,
        ty: &TypeRef,
        table: &InferenceTable<'s>,
    ) -> Result<Ty<'s>, ReadError> {
        self.lower_type_ref_with_mode(ty, ImplTraitMode::Opaque, Some(table))
    }

    /// Lower a function parameter type, where `impl Trait` introduces an anonymous type parameter.
    ///
    /// `fn visit(value: impl Display)` is generic over a hidden function parameter constrained by
    /// `Display`; it is not the opaque return type produced by `fn make() -> impl Display`.
    pub(crate) fn lower_parameter_type(&mut self, ty: &TypeRef) -> Result<Ty<'s>, ReadError> {
        self.lower_type_ref_with_mode(ty, ImplTraitMode::Argument, None)
    }

    pub(crate) fn lower_type_ref_with_mode(
        &mut self,
        ty: &TypeRef,
        impl_trait_mode: ImplTraitMode,
        inference: Option<&InferenceTable<'s>>,
    ) -> Result<Ty<'s>, ReadError> {
        if self.type_ref_depth >= MAX_TYPE_LOWERING_DEPTH {
            self.report_limit("type_ref_depth", Some(MAX_TYPE_LOWERING_DEPTH));
            return Ok(self.cx.unknown());
        }

        self.type_ref_depth += 1;
        let result = self.lower_type_ref_with_mode_inner(ty, impl_trait_mode, inference);
        self.type_ref_depth -= 1;
        result
    }

    fn lower_type_ref_with_mode_inner(
        &mut self,
        ty: &TypeRef,
        impl_trait_mode: ImplTraitMode,
        inference: Option<&InferenceTable<'s>>,
    ) -> Result<Ty<'s>, ReadError> {
        match ty {
            TypeRef::Unknown(_) => Ok(self.cx.unknown()),
            TypeRef::Pattern(pattern) => {
                // For fields in `core`, treat `pattern_type!(*const T is !null)` as
                // `*const T`. A user macro with the same name can mean anything.
                let Some(base) = pattern.sysroot_field_base() else {
                    return Ok(self.cx.unknown());
                };
                self.lower_type_ref_with_mode(base, impl_trait_mode, inference)
            }
            TypeRef::DynTrait(bounds) => {
                // Only the ordinary trait supplies methods and associated types. Auto traits
                // are separate predicates, so `dyn Send + Reader` has the same shape as
                // `dyn Reader + Send`.
                let mut principal = None;
                let mut auto_traits = Vec::new();
                for trait_ty in bounds.iter().filter_map(TypeBound::required_trait_ty) {
                    // Bound lowering needs a Self argument even though the object leaves it hidden.
                    let Some(bound) = self.lower_trait_ref_with_mode(
                        trait_ty,
                        self.cx.unknown(),
                        impl_trait_mode,
                        inference,
                    )?
                    else {
                        return Ok(self.cx.unknown());
                    };
                    let Some(data) = self.item_paths.items().trait_data(bound.application.def)?
                    else {
                        return Ok(self.cx.unknown());
                    };
                    if data.is_auto {
                        auto_traits.push(bound.application.def);
                    } else if principal.replace(bound).is_some() {
                        return Ok(self.cx.unknown());
                    }
                }
                // TODO: Represent objects with only auto traits, such as `dyn Send`.
                let Some(bound) = principal else {
                    return Ok(self.cx.unknown());
                };
                let lifetime = bounds
                    .iter()
                    .find_map(|bound| match bound {
                        TypeBound::Lifetime(lifetime) => Some(lifetime),
                        _ => None,
                    })
                    .map(|lifetime| self.lower_lifetime(lifetime))
                    .transpose()?
                    .unwrap_or(Region(ir::ReErased));

                // Self was only needed by bound lowering. Drop that first argument from both
                // the trait and its associated bindings: [Unknown, Request] becomes [Request].
                Ok(self.cx.dyn_ty(
                    bound.application.def,
                    List::new(self.cx, &bound.application.args[1..]),
                    bound
                        .associated_types
                        .iter()
                        .map(|binding| DynAssocTypeBinding {
                            associated_ty: binding.projection.associated_ty,
                            args: List::new(self.cx, &binding.projection.args[1..]),
                            ty: binding.ty,
                        }),
                    auto_traits,
                    lifetime,
                ))
            }
            TypeRef::Infer => Ok(inference
                .map(|table| table.new_type_var())
                .unwrap_or(self.cx.unknown())),
            TypeRef::Never => Ok(self.cx.never()),
            TypeRef::Unit => Ok(self.cx.unit()),
            TypeRef::Tuple(types) => Ok(self.cx.tuple(
                types
                    .iter()
                    .map(|ty| self.lower_type_ref_with_mode(ty, impl_trait_mode, inference))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            TypeRef::Reference {
                lifetime,
                mutability,
                inner,
            } => {
                let lifetime = lifetime
                    .as_ref()
                    .map(|lifetime| self.lower_lifetime(lifetime))
                    .transpose()?
                    .unwrap_or(Region(ir::ReErased));
                let inner = self.lower_type_ref_with_mode(inner, impl_trait_mode, inference)?;
                // The borrow is known even when its referent is not. Keep `&Missing` distinct
                // from `Missing`; only a written `_` creates an inference variable here.
                Ok(self
                    .cx
                    .reference_with_lifetime(lifetime, *mutability, inner))
            }
            TypeRef::RawPointer { mutability, inner } => Ok(self.cx.raw_pointer(
                *mutability,
                self.lower_type_ref_with_mode(inner, impl_trait_mode, inference)?,
            )),
            TypeRef::Slice(inner) => Ok(self.cx.slice(self.lower_type_ref_with_mode(
                inner,
                impl_trait_mode,
                inference,
            )?)),
            TypeRef::Array { inner, len } => Ok(self.cx.array(
                self.lower_type_ref_with_mode(inner, impl_trait_mode, inference)?,
                self.lower_const(
                    len.as_ref().map(ConstExpr::as_str),
                    self.cx
                        .primitive(PrimitiveTy::UnsignedInt(UnsignedIntTy::Usize)),
                )?,
            )),
            TypeRef::FnPointer { params, ret } => Ok(self.cx.fn_pointer(
                &params
                    .iter()
                    .map(|param| self.lower_type_ref_with_mode(param, impl_trait_mode, inference))
                    .collect::<Result<Vec<_>, _>>()?,
                self.lower_type_ref_with_mode(ret, impl_trait_mode, inference)?,
            )),
            TypeRef::ImplTrait(_) if impl_trait_mode == ImplTraitMode::Argument => self
                .next_argument_impl_trait_param()?
                .map(|param| self.param_ty(param))
                .map_or(Ok(self.cx.unknown()), Ok),
            TypeRef::ImplTrait(bounds) => {
                let id = OpaqueTyId(self.next_opaque_index());
                let opaque = self.opaque(id)?;
                let self_ty = self.cx.opaque(opaque);
                let mut lowered_bounds = Vec::new();
                for bound in bounds {
                    let Some(trait_ty) = bound.required_trait_ty() else {
                        continue;
                    };
                    if let Some(bound) = self.lower_trait_ref(trait_ty, self_ty)? {
                        lowered_bounds.push(bound);
                    }
                }
                self.opaque_bounds.push((opaque, lowered_bounds));
                Ok(self_ty)
            }
            TypeRef::Path(path) => self.lower_type_path(path, impl_trait_mode, inference),
        }
    }

    fn opaque(&self, id: OpaqueTyId) -> Result<OpaqueTy<'s>, ReadError> {
        let opaque = OpaqueTyRef {
            owner: self.owner,
            id,
        };
        let generics = self.item_paths.generics().generics(self.owner)?;
        Ok(OpaqueTy {
            opaque,
            args: self
                .subst
                .args_for(self.cx, generics.iter().map(|p| p.param())),
        })
    }

    /// Allocate the next opaque occurrence ordinal for the active owner.
    ///
    /// Alias bodies can temporarily change `self.owner` during the same session, so each owner
    /// keeps its own counter. Replaying a complete signature walk then produces the same refs.
    fn next_opaque_index(&mut self) -> usize {
        if let Some((_, index)) = self
            .opaque_indices
            .iter_mut()
            .find(|(owner, _)| *owner == self.owner)
        {
            let current = *index;
            *index += 1;
            current
        } else {
            self.opaque_indices.push((self.owner, 1));
            0
        }
    }

    /// Match the next parameter-position `impl Trait` syntax node to its precomputed parameter ref.
    fn next_argument_impl_trait_param(&mut self) -> Result<Option<TypeParamRef>, ReadError> {
        let index = if let Some((_, index)) = self
            .argument_impl_trait_indices
            .iter_mut()
            .find(|(owner, _)| *owner == self.owner)
        {
            let current = *index;
            *index += 1;
            current
        } else {
            self.argument_impl_trait_indices.push((self.owner, 1));
            0
        };

        Ok(self
            .item_paths
            .generics()
            .generics(self.owner)?
            .iter_self()
            .filter_map(|param| {
                matches!(param.source(), GenericParamSource::ArgumentImplTrait(_))
                    .then_some(param.param())
            })
            .nth(index)
            .and_then(|param| match param {
                GenericParamRef::Type(param) => Some(param),
                GenericParamRef::Lifetime(_) | GenericParamRef::Const(_) => None,
            }))
    }
}
