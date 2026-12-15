//! Type declarations reached through a function signature or trait header.

use rg_ir_model::{
    DefMapRef, FunctionRef, GenericParamRef, SemanticItemRef, identity::DeclarationRef,
};
use rg_item_tree::{LangItem, TraitBoundModifier, TypeBound};
use rg_semantic_ir::{GenericParamSource, GenericsQuery, ItemStoreQuery};
use rg_std::UniqueVec;
use rg_ty::{
    Clause, GenericArg, Ty, lookup::ItemPathQuery, lowering::TypePathResolver,
    signature::SemanticSignatureQuery,
};

use super::{IndexedType, TyView};
use crate::{IndexedViewDb, body::BodyResolutionView};

impl TyView<'_, '_> {
    /// A function item's type omits its signature. A trait can also have bounds on
    /// `Self` even though the trait itself is not a value.
    pub fn signature_type_declarations(
        &self,
        item: SemanticItemRef,
    ) -> anyhow::Result<UniqueVec<DeclarationRef>> {
        let collect = |resolver: &dyn TypePathResolver| {
            let signatures = SemanticSignatureQuery::with_resolver(self.db, self.db, resolver);
            let mut types = SignatureTypes::default();
            if let SemanticItemRef::Function(function) = item {
                types.collect_function(self.db, &signatures, function)?;
            }
            let bounds = signatures.predicates(item.into())?;
            if !bounds.is_empty() || types.include_sized {
                let lookup = self.db.item_lookup_query(item.origin().origin_crate())?;
                let sized = lookup.lang_trait(LangItem::Sized);
                for clause in bounds {
                    types.collect_bound(clause, sized);
                }
                if types.is_async
                    && let Some(future) = lookup.lang_trait(LangItem::Future)
                {
                    types.declarations.push(future.into());
                }
                if types.include_sized
                    && let Some(sized) = sized
                {
                    types.declarations.push(sized.into());
                }
            }
            Ok(Some(types.declarations))
        };
        let types = match item.origin() {
            DefMapRef::Body(body) => {
                BodyResolutionView::new(self.db).with_type_resolver(body, collect)?
            }
            DefMapRef::Crate(_) => collect(&ItemPathQuery::new(self.db, self.db))?,
        };
        Ok(types.unwrap_or_default())
    }
}

/// Anonymous parameters carry the bounds of each written `impl Trait` argument.
#[derive(Default)]
struct SignatureTypes {
    declarations: UniqueVec<DeclarationRef>,
    anonymous: UniqueVec<GenericParamRef>,
    is_async: bool,
    include_sized: bool,
}

impl SignatureTypes {
    fn collect_function<'a>(
        &mut self,
        db: &'a IndexedViewDb<'_>,
        signatures: &SemanticSignatureQuery<
            'a,
            &'a IndexedViewDb<'_>,
            &'a IndexedViewDb<'_>,
            &dyn TypePathResolver,
        >,
        function: FunctionRef,
    ) -> anyhow::Result<()> {
        let Some(signature) = signatures.function(function)? else {
            return Ok(());
        };
        for param in &signature.params {
            IndexedType::collect_type_declarations(param, &mut self.declarations);
        }
        // Read the written output even if there is no sysroot to resolve the future.
        IndexedType::collect_type_declarations(signature.body_output(), &mut self.declarations);
        self.is_async = signature.qualifiers.is_async;
        self.include_sized = self.is_async;

        let generics = GenericsQuery::new(db).generics(function.into())?;
        for param in generics.iter_self() {
            if let GenericParamSource::ArgumentImplTrait(bounds) = param.source() {
                self.anonymous.push(param.param());
                self.include_sized |= Self::sized_by_default(bounds);
            }
        }
        let Some(data) = ItemStoreQuery::new(db).function_data(function)? else {
            return Ok(());
        };
        let results = data.signature.return_impl_traits();
        if !results.is_empty() {
            self.include_sized |= results.into_iter().any(Self::sized_by_default);
            for bound in signatures.return_type_bounds(function)? {
                self.declarations.push(bound.application.def.into());
                IndexedType::collect_type_arg_declarations(
                    &bound.application.args,
                    &mut self.declarations,
                );
                for binding in bound.associated_types {
                    IndexedType::collect_type_declarations(&binding.ty, &mut self.declarations);
                }
            }
        }
        Ok(())
    }

    fn sized_by_default(bounds: &[TypeBound]) -> bool {
        !bounds.iter().any(|bound| {
            matches!(
                bound,
                TypeBound::Trait {
                    modifier: TraitBoundModifier::Maybe,
                    ..
                }
            )
        })
    }

    /// Match rust-analyzer's distinction between `T: Source<Item = Reply>` and
    /// `impl Source<Item = Reply>`. Both link Source. The latter also links Reply.
    fn collect_bound(&mut self, clause: Clause, sized: Option<rg_ir_model::TraitDefRef>) {
        match clause {
            Clause::Implemented(bound) => {
                if Some(bound.def) != sized {
                    self.declarations.push(bound.def.into());
                }
                if self.is_anonymous(bound.self_ty()) {
                    IndexedType::collect_type_arg_declarations(&bound.args, &mut self.declarations);
                }
            }
            Clause::AliasEq { alias, ty } => {
                // Projection arguments start with the trait's Self type.
                if self.is_anonymous(alias.args.first().and_then(GenericArg::as_ty)) {
                    IndexedType::collect_type_declarations(&ty, &mut self.declarations);
                }
            }
        }
    }

    fn is_anonymous(&self, subject: Option<&Ty>) -> bool {
        matches!(subject, Some(Ty::Param(param)) if self.anonymous.contains(&GenericParamRef::Type(*param)))
    }
}
