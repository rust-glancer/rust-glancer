//! Lower declaration signatures, receiver types, and bounds into solver types.
//!
//! Each signature uses one source walk so its anonymous parameters and opaque occurrences keep their
//! identities. These are templates: call-specific variables are introduced during instantiation.

use rg_def_map::DefMapSource;
use rg_ir_model::{
    ConstRef, EnumVariantRef, FieldRef, FunctionRef, GenericDefRef, GenericParamRef, ImplRef,
    ItemOwner, StaticRef, TraitDefRef, TypeAliasRef, TypeParamRef,
};
use rg_item_tree::{FieldList, ParamKind, SelfParamKind, TypeRef};
use rg_semantic_ir::{GenericParamSource, SelfTypeOwner, SemanticItemSource, TypePathContext};
use rg_source::ReadError;
use rustc_type_ir::{
    ClauseKind,
    inherent::{GenericArgs as _, IntoKind as _, Term as _},
};

use super::TypeLoweringQuery;
use crate::{
    ConstructorRef,
    lowering::{TypeLoweringAnchor, TypeLoweringEnv, TypePathResolver, session::ImplTraitMode},
    solver::{
        AdtTy, AssocTypeBinding, CallableSignature, Clause, DefId, GenericArgs, ImplHeader, List,
        OpaqueTy, SolverInterner, TraitApplication, TraitRefLowering, Ty,
    },
};

pub(crate) struct TraitHeader<'s> {
    pub owner: TraitDefRef,
    pub self_ty: Ty<'s>,
    pub clauses: Vec<Clause<'s>>,
}

impl<'lower, 'query, D, I, R> TypeLoweringQuery<'lower, 'query, D, I, R>
where
    D: DefMapSource,
    I: SemanticItemSource<'query>,
    R: TypePathResolver,
{
    pub fn function<'s>(
        &self,
        cx: SolverInterner<'s>,
        function: FunctionRef,
    ) -> Result<Option<CallableSignature<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().function_data(function)? else {
            return Ok(None);
        };
        let Some(context) = self
            .item_paths
            .items()
            .type_path_context_for_function(function)?
        else {
            return Ok(None);
        };
        let owner = GenericDefRef::Function(function);
        let implicit_self_ty = match data.owner {
            ItemOwner::Impl(id) => self
                .impl_header(cx, ImplRef::new(function.store.origin, id))?
                .map(|header| header.self_ty)
                .unwrap_or_else(|| cx.unknown()),
            ItemOwner::Trait(_) => {
                let generics = self.item_paths.generics().generics(owner)?;
                generics
                    .iter()
                    .enumerate()
                    .find_map(|(index, param)| {
                        matches!(param.source(), GenericParamSource::TraitSelf).then(|| {
                            cx.param_arg(param.param(), index)
                                .as_ty()
                                .expect("Self is a type")
                        })
                    })
                    .unwrap_or_else(|| cx.unknown())
            }
            ItemOwner::Module(_) => cx.unknown(),
        };
        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(owner, TypeLoweringAnchor::Context(context)),
        )?;

        // One session walks parameters in source order so each APIT occurrence receives the same
        // owner-local ID in every query.
        let mut params = Vec::with_capacity(data.signature.params().len());
        for param in data.signature.params() {
            let ty = match &param.ty {
                Some(ty) => session.lower_parameter_type(ty)?,
                None => match param.kind {
                    ParamKind::SelfParam(SelfParamKind::Value) => implicit_self_ty,
                    ParamKind::SelfParam(SelfParamKind::Reference { mutability }) => {
                        cx.reference(mutability, implicit_self_ty)
                    }
                    ParamKind::SelfParam(SelfParamKind::Explicit)
                    | ParamKind::Normal
                    | ParamKind::Variadic => cx.unknown(),
                },
            };
            params.push(ty);
        }
        let qualifiers = data.signature.qualifiers();
        let output = session.lower_function_output(&data.signature)?;
        let (call_return, async_output) = if qualifiers.is_async {
            (cx.opaque(session.async_future()?), Some(output))
        } else {
            (output, None)
        };
        Ok(Some(CallableSignature {
            params: List::new(cx, &params),
            call_return,
            async_output,
            qualifiers,
        }))
    }

    /// `Wrapper<T>` as a value takes the tuple fields and returns `Wrapper<T>`. Use the
    /// nominal owner's generic parameters in both places so one substitution applies to both.
    pub(crate) fn constructor<'s>(
        &self,
        cx: SolverInterner<'s>,
        constructor: ConstructorRef,
    ) -> Result<Option<CallableSignature<'s>>, ReadError> {
        let items = self.item_paths.items();
        let (module, fields) = match constructor {
            ConstructorRef::Struct(def) => {
                let Some(data) = items
                    .semantic_item_view(def.into())?
                    .and_then(|item| item.struct_data())
                else {
                    return Ok(None);
                };
                (data.owner, &data.fields)
            }
            ConstructorRef::Variant(variant) => {
                let Some(data) = items.enum_variant_data(variant)? else {
                    return Ok(None);
                };
                (data.owner_module, &data.variant.fields)
            }
        };
        let FieldList::Tuple(fields) = fields else {
            return Ok(None);
        };

        let def = constructor.owner();
        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(
                def.into(),
                TypeLoweringAnchor::Context(TypePathContext::module(module)),
            ),
        )?;
        let params = fields
            .iter()
            .map(|field| session.lower_type_ref(field.ty.field_type_for_inference()))
            .collect::<Result<Vec<_>, _>>()?;
        let call_return = cx.adt(AdtTy {
            def,
            args: GenericArgs::identity_for_item(cx, DefId::Adt(def)),
        });
        Ok(Some(CallableSignature {
            params: List::new(cx, &params),
            call_return,
            async_output: None,
            qualifiers: Default::default(),
        }))
    }

    /// Lower the bounds on a declaration, including those inherited from an enclosing owner.
    ///
    /// In `impl Widget where Self::Item: Clone`, the bound needs to look up an alias in the same
    /// impl. Reading the receiver separately lets that lookup finish without lowering this bound
    /// again. Function signatures are also read separately from their requirements.
    pub(crate) fn predicates<'s>(
        &self,
        cx: SolverInterner<'s>,
        owner: GenericDefRef,
    ) -> Result<Option<Vec<Clause<'s>>>, ReadError> {
        let Some(context) = self
            .item_paths
            .items()
            .type_path_context_for_generic_def(owner)?
        else {
            return Ok(None);
        };
        self.session(
            cx,
            TypeLoweringEnv::new(owner, TypeLoweringAnchor::Context(context)),
        )?
        .lower_clauses()
        .map(Some)
    }

    /// Group a parameter's clauses back into trait bounds for display, including `impl Trait`.
    /// An equality belongs beside a trait only if looking up its associated name produces the
    /// same complete projection. Equal argument lists alone cannot identify the declaring trait,
    /// and inherited types may use different arguments after a supertrait substitution.
    pub(crate) fn function_type_param_bounds<'s>(
        &self,
        cx: SolverInterner<'s>,
        param: TypeParamRef,
    ) -> Result<Vec<TraitRefLowering<'s>>, ReadError> {
        let GenericDefRef::Function(_) = param.owner else {
            return Ok(Vec::new());
        };
        let Some(context) = self
            .item_paths
            .items()
            .type_path_context_for_generic_def(param.owner)?
        else {
            return Ok(Vec::new());
        };
        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(param.owner, TypeLoweringAnchor::Context(context)),
        )?;
        let clauses = session.lower_clauses()?;
        let subject = session.param_ty(param);
        let mut bounds = Vec::new();
        for clause in &clauses {
            let ClauseKind::Trait(predicate) = clause.kind().skip_binder() else {
                continue;
            };
            let DefId::Trait(def) = predicate.trait_ref.def_id else {
                continue;
            };
            let application = TraitApplication {
                def,
                args: predicate.trait_ref.args,
            };
            if application.self_ty() != Some(subject) {
                continue;
            }
            let mut associated_types = Vec::new();
            for clause in &clauses {
                let ClauseKind::Projection(predicate) = clause.kind().skip_binder() else {
                    continue;
                };
                let DefId::TypeAlias(associated_ty) = predicate.projection_term.def_id() else {
                    continue;
                };
                let Some(data) = self.item_paths.items().type_alias_data(associated_ty)? else {
                    continue;
                };
                let Some(projection) =
                    session.associated_type_projection(&application, &data.name)?
                else {
                    continue;
                };
                if projection.associated_ty == associated_ty
                    && projection.args == predicate.projection_term.args
                {
                    associated_types.push(AssocTypeBinding {
                        projection,
                        ty: predicate.term.expect_ty(),
                    });
                }
            }
            bounds.push(TraitRefLowering {
                application,
                associated_types,
            });
        }
        Ok(bounds)
    }

    pub fn field_ty<'s>(
        &self,
        cx: SolverInterner<'s>,
        field: FieldRef,
    ) -> Result<Option<Ty<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().field_data(field)? else {
            return Ok(None);
        };
        let owner = GenericDefRef::TypeDef(field.owner);

        self.session(
            cx,
            TypeLoweringEnv::new(
                owner,
                TypeLoweringAnchor::Context(TypePathContext::module(data.owner_module)),
            ),
        )?
        .lower_type_ref(data.field.ty.field_type_for_inference())
        .map(Some)
    }

    pub fn enum_variant_field_ty<'s>(
        &self,
        cx: SolverInterner<'s>,
        variant: EnumVariantRef,
        field_index: usize,
    ) -> Result<Option<Ty<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().enum_variant_data(variant)? else {
            return Ok(None);
        };
        let Some(field) = data.variant.fields.fields().get(field_index) else {
            return Ok(None);
        };
        let owner = GenericDefRef::TypeDef(data.owner);

        self.session(
            cx,
            TypeLoweringEnv::new(
                owner,
                TypeLoweringAnchor::Context(TypePathContext::module(data.owner_module)),
            ),
        )?
        .lower_type_ref(field.ty.field_type_for_inference())
        .map(Some)
    }

    pub fn const_ty<'s>(
        &self,
        cx: SolverInterner<'s>,
        konst: ConstRef,
    ) -> Result<Option<Ty<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().const_data(konst)? else {
            return Ok(None);
        };
        let Some(ty) = data.signature.ty() else {
            return Ok(Some(cx.unknown()));
        };
        let Some(context) = self
            .item_paths
            .items()
            .type_path_context_for_owner(konst.store.origin, data.owner)?
        else {
            return Ok(None);
        };

        self.session(
            cx,
            TypeLoweringEnv::new(
                GenericDefRef::Const(konst),
                TypeLoweringAnchor::Context(context),
            ),
        )?
        .lower_type_ref(ty)
        .map(Some)
    }

    pub fn static_ty<'s>(
        &self,
        cx: SolverInterner<'s>,
        static_ref: StaticRef,
    ) -> Result<Option<Ty<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().static_data(static_ref)? else {
            return Ok(None);
        };
        let Some(ty) = &data.ty else {
            return Ok(Some(cx.unknown()));
        };

        self.session(
            cx,
            TypeLoweringEnv::new(
                GenericDefRef::Static(static_ref),
                TypeLoweringAnchor::Context(TypePathContext::module(data.owner)),
            ),
        )?
        .lower_type_ref(ty)
        .map(Some)
    }

    pub(crate) fn trait_header<'s>(
        &self,
        cx: SolverInterner<'s>,
        trait_ref: TraitDefRef,
    ) -> Result<Option<TraitHeader<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().trait_data(trait_ref)? else {
            return Ok(None);
        };
        let owner = GenericDefRef::Trait(trait_ref);
        let generics = self.item_paths.generics().generics(owner)?;
        let Some(self_param) = generics.iter().find_map(|param| {
            matches!(param.source(), GenericParamSource::TraitSelf).then_some(param.param())
        }) else {
            return Ok(None);
        };
        let GenericParamRef::Type(self_param) = self_param else {
            return Ok(None);
        };
        let self_ty = cx
            .param_arg(GenericParamRef::Type(self_param), 0)
            .as_ty()
            .expect("trait Self is a type");

        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(
                owner,
                TypeLoweringAnchor::Context(TypePathContext::module(data.owner)),
            ),
        )?;
        let clauses = session.lower_clauses()?;

        Ok(Some(TraitHeader {
            owner: trait_ref,
            self_ty,
            clauses,
        }))
    }

    pub fn type_alias_ty<'s>(
        &self,
        cx: SolverInterner<'s>,
        alias: TypeAliasRef,
    ) -> Result<Option<Ty<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().type_alias_data(alias)? else {
            return Ok(None);
        };
        let Some(context) = self
            .item_paths
            .items()
            .type_path_context_for_owner(alias.store.origin, data.owner)?
        else {
            return Ok(None);
        };

        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(
                GenericDefRef::TypeAlias(alias),
                TypeLoweringAnchor::Context(context),
            ),
        )?;
        session.lower_alias(alias, &[]).map(Some)
    }

    pub(crate) fn opaque_bounds_for_owner<'s>(
        &self,
        cx: SolverInterner<'s>,
        owner: GenericDefRef,
    ) -> Result<Vec<(OpaqueTy<'s>, Vec<TraitRefLowering<'s>>)>, ReadError> {
        let Some(context) = self
            .item_paths
            .items()
            .type_path_context_for_generic_def(owner)?
        else {
            return Ok(Vec::new());
        };

        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(owner, TypeLoweringAnchor::Context(context)),
        )?;

        match owner {
            GenericDefRef::Function(function) => {
                let Some(data) = self.item_paths.items().function_data(function)? else {
                    return Ok(Vec::new());
                };
                for param in data.signature.params() {
                    if let Some(ty) = &param.ty {
                        session.lower_parameter_type(ty)?;
                    }
                }
                let output = session.lower_function_output(&data.signature)?;
                if data.signature.qualifiers().is_async {
                    session.record_async_future_bounds(output)?;
                }
            }
            GenericDefRef::TypeAlias(alias) => {
                session.lower_alias(alias, &[])?;
            }
            GenericDefRef::Const(konst) => {
                if let Some(ty) = self
                    .item_paths
                    .items()
                    .const_data(konst)?
                    .and_then(|data| data.signature.ty())
                {
                    session.lower_type_ref(ty)?;
                }
            }
            GenericDefRef::Static(static_ref) => {
                if let Some(ty) = self
                    .item_paths
                    .items()
                    .static_data(static_ref)?
                    .and_then(|data| data.ty.as_ref())
                {
                    session.lower_type_ref(ty)?;
                }
            }
            GenericDefRef::TypeDef(_) | GenericDefRef::Trait(_) | GenericDefRef::Impl(_) => {}
        }

        Ok(session.into_opaque_bounds())
    }

    pub fn impl_header<'s>(
        &self,
        cx: SolverInterner<'s>,
        impl_ref: ImplRef,
    ) -> Result<Option<ImplHeader<'s>>, ReadError> {
        let Some(data) = self.item_paths.items().impl_data(impl_ref)? else {
            return Ok(None);
        };
        let owner = GenericDefRef::Impl(impl_ref);
        let context = TypePathContext {
            module: data.owner,
            self_owner: Some(SelfTypeOwner::Impl(impl_ref)),
        };

        let mut session = self.session(
            cx,
            TypeLoweringEnv::new(owner, TypeLoweringAnchor::Context(context)),
        )?;
        let self_ty = session.lower_type_ref(&data.self_ty)?;
        // Matching a receiver must not resolve associated bindings or predicates: those can
        // themselves name an alias whose discovery needs this header.
        let trait_ref = if let Some(trait_ty @ TypeRef::Path(path)) = &data.trait_ref
            && let Some(trait_ref) = session.resolve_trait_def(trait_ty)?
        {
            Some(session.lower_trait_application(
                path,
                trait_ref,
                self_ty,
                ImplTraitMode::Opaque,
                None,
            )?)
        } else {
            None
        };

        Ok(Some(ImplHeader {
            owner: impl_ref,
            self_ty,
            trait_ref,
        }))
    }
}
