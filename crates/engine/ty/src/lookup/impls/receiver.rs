//! Receiver matching after the relevant impl universe has been discovered.
//!
//! Inherent items start from the receiver, because an inherent impl belongs to that receiver shape.
//! Trait items start from a declaration name or completion surface, which identifies relevant
//! traits before this module narrows each trait's impls by `Self`. Both paths finish here and retain
//! the evidence needed to instantiate an item selected from the matching impl.

use rg_def_map::DefMapSource;
use rg_ir_model::{ImplRef, TraitApplicability, TraitDefRef, TraitImplRef};
use rg_semantic_ir::{AssociatedItemFilter, SemanticItemSource};
use rg_source::ReadError;
use rg_std::UniqueVec;

use super::ImplQuery;
use crate::{
    Substitution, Ty,
    solver::SolverScope,
    trait_selection::{TraitSelection, TraitSelectionQuery},
};

/// One inherent impl whose canonical `Self` header matched a receiver.
///
/// For `impl<T> [T]` and receiver `[User]`, `subst` retains `T = User`. Item adapters must carry
/// this match forward instead of recovering the same binding from the impl header a second time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InherentImplMatch {
    impl_ref: ImplRef,
    subst: Substitution,
    applicability: TraitApplicability,
}

impl InherentImplMatch {
    pub fn impl_ref(&self) -> ImplRef {
        self.impl_ref
    }

    pub fn subst(&self) -> &Substitution {
        &self.subst
    }

    pub fn applicability(&self) -> TraitApplicability {
        self.applicability
    }
}

/// Applicable inherent and trait impls for one canonical receiver type.
///
/// Inherent matches retain owner substitutions. Trait matches retain a [`TraitSelection`]
/// because it also carries the instantiated trait arguments and how much was proved. Both are
/// owned results after the trial table has been released. Consumers can adapt them into methods,
/// associated functions, constants, or completion declarations.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReceiverImplMatches {
    inherent: UniqueVec<InherentImplMatch>,
    traits: UniqueVec<TraitSelection>,
}

impl ReceiverImplMatches {
    pub fn inherent(&self) -> &[InherentImplMatch] {
        self.inherent.as_slice()
    }

    pub fn traits(&self) -> &[TraitSelection] {
        self.traits.as_slice()
    }

    /// Append another visible impl universe while preserving discovery order.
    ///
    /// Exact duplicate matches collapse here. Overlapping trait impls with different selections
    /// remain separate candidates because their proof evidence makes the values unequal.
    pub fn extend(&mut self, other: Self) {
        self.inherent.extend(other.inherent);
        self.traits.extend(other.traits);
    }
}

impl<'query, D, I, R> ImplQuery<'query, D, I, R>
where
    D: DefMapSource + Clone,
    I: SemanticItemSource<'query> + Clone,
    R: SolverScope,
{
    /// Match inherent impls plus an already-discovered set of relevant traits.
    /// The member filter narrows inherent owners; the caller has already selected the traits.
    pub fn matches_for_receiver_with_traits(
        &self,
        receiver_ty: &Ty,
        trait_refs: impl IntoIterator<Item = TraitDefRef>,
        inherent_filter: AssociatedItemFilter<'_>,
    ) -> Result<ReceiverImplMatches, ReadError> {
        let mut matches = self.inherent_matches_for_receiver(receiver_ty, inherent_filter)?;
        matches.extend(self.trait_matches_for_receiver(receiver_ty, trait_refs)?);
        Ok(matches)
    }

    /// Match only impls of already-discovered traits for one receiver.
    pub fn trait_matches_for_receiver(
        &self,
        receiver_ty: &Ty,
        trait_refs: impl IntoIterator<Item = TraitDefRef>,
    ) -> Result<ReceiverImplMatches, ReadError> {
        let mut matches = ReceiverImplMatches::default();
        matches
            .traits
            .extend(self.trait_selections_for_receiver(receiver_ty, trait_refs)?);
        Ok(matches)
    }

    /// Match saved inherent impls for one receiver without opening any trait candidate universe.
    fn inherent_matches_for_receiver(
        &self,
        receiver_ty: &Ty,
        filter: AssociatedItemFilter<'_>,
    ) -> Result<ReceiverImplMatches, ReadError> {
        let mut inherent_impls = UniqueVec::new();
        for receiver in receiver_ty.as_adts() {
            rg_std::check_cancel!(self.context, "match receiver impls");
            let candidates = self
                .context
                .item_lookup()
                .inherent_impls_for_type(receiver.def, filter)?;
            inherent_impls.extend(candidates);
        }

        let mut matches =
            self.inherent_matches_for_receiver_from_impls(receiver_ty, inherent_impls, filter)?;

        // Builtin types and trait objects have no `TypeDefRef` index key. Keep this routing rule
        // beside the structural index it selects: being "unkeyed" is a property of the lookup
        // strategy, not a general property that the type model needs to expose.
        let has_structural_self_head = matches!(
            receiver_ty,
            Ty::Unit
                | Ty::Never
                | Ty::Primitive(_)
                | Ty::Tuple(_)
                | Ty::Array { .. }
                | Ty::Slice(_)
                | Ty::Reference { .. }
                | Ty::RawPointer { .. }
                | Ty::FnPointer { .. }
                | Ty::Closure(_)
                | Ty::FnDef(_)
                | Ty::Dyn(_)
        );
        if has_structural_self_head {
            let candidates = self
                .context
                .item_lookup()
                .structural_inherent_impls(filter)?;
            matches.extend(self.inherent_matches_for_receiver_from_impls(
                receiver_ty,
                candidates,
                filter,
            )?);
        }

        Ok(matches)
    }

    /// Select saved impls for traits already discovered from an item name or completion surface.
    fn trait_selections_for_receiver(
        &self,
        receiver_ty: &Ty,
        trait_refs: impl IntoIterator<Item = TraitDefRef>,
    ) -> Result<UniqueVec<TraitSelection>, ReadError> {
        let mut selections = UniqueVec::new();

        for trait_ref in trait_refs {
            rg_std::check_cancel!(self.context, "match receiver impls");
            let candidates =
                super::TraitImplFilter::from(receiver_ty).candidates(&self.context, trait_ref)?;
            selections
                .extend(self.trait_selections_for_receiver_from_impls(receiver_ty, candidates)?);
        }

        Ok(selections)
    }

    /// Select an explicit, already-narrowed impl set, such as a current-body overlay.
    pub fn trait_selections_for_receiver_from_impls(
        &self,
        receiver_ty: &Ty,
        trait_impls: impl IntoIterator<Item = TraitImplRef>,
    ) -> Result<UniqueVec<TraitSelection>, ReadError> {
        let mut selections = UniqueVec::new();
        for trait_impl in trait_impls {
            rg_std::check_cancel!(self.context, "match receiver impls");
            let Some(selection) = self.trait_impl_selection_for_ty(trait_impl, receiver_ty)? else {
                continue;
            };
            selections.push(selection);
        }
        Ok(selections)
    }

    /// Match a caller-selected impl universe while retaining all instantiation evidence.
    ///
    /// Body lookup uses this for current-body overlays. Index routing remains outside this
    /// operation, while the canonical header match and trait proof remain shared.
    pub fn matches_for_receiver_from_impls(
        &self,
        receiver_ty: &Ty,
        inherent_impls: UniqueVec<ImplRef>,
        trait_impls: UniqueVec<TraitImplRef>,
        inherent_filter: AssociatedItemFilter<'_>,
    ) -> Result<ReceiverImplMatches, ReadError> {
        let mut matches = self.inherent_matches_for_receiver_from_impls(
            receiver_ty,
            inherent_impls,
            inherent_filter,
        )?;
        matches
            .traits
            .extend(self.trait_selections_for_receiver_from_impls(receiver_ty, trait_impls)?);
        Ok(matches)
    }

    /// Match an explicit inherent impl set while retaining receiver substitutions.
    fn inherent_matches_for_receiver_from_impls(
        &self,
        receiver_ty: &Ty,
        inherent_impls: impl IntoIterator<Item = ImplRef>,
        filter: AssociatedItemFilter<'_>,
    ) -> Result<ReceiverImplMatches, ReadError> {
        let item_query = self.context.item_paths().items();
        let selection = TraitSelectionQuery::with_resolver(self.context.clone(), &self.resolver);
        let mut matches = ReceiverImplMatches::default();

        for impl_ref in inherent_impls {
            rg_std::check_cancel!(self.context, "match receiver impls");
            let Some(impl_data) = item_query.impl_data(impl_ref)? else {
                continue;
            };
            if impl_data.trait_ref.is_some() {
                continue;
            }

            // A macro can supply any constant name. Wait for the receiver match so that
            // `bool::from_str` doesn't expand the integer impls. Check the name before
            // proving bounds, since the path may refer to a function.
            let has_requested_const = || {
                let AssociatedItemFilter::ConstNamed(name) = filter else {
                    return Ok(true);
                };
                Ok(item_query
                    .associated_const_by_name(impl_ref.member_store(), name)?
                    .is_some())
            };
            let Some(selected) =
                selection.select_impl(impl_ref, receiver_ty, has_requested_const)?
            else {
                continue;
            };
            let subst = selected.subst;
            let applicability = selected.applicability;
            if !applicability.is_applicable() {
                continue;
            }
            let candidate = InherentImplMatch {
                impl_ref,
                subst,
                applicability,
            };
            matches.inherent.push(candidate);
        }

        Ok(matches)
    }
}
