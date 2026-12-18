//! Reuse the effect of an attribute when just the body of its item changes.

use std::sync::Arc;

use rg_ir_model::{CrateRef, ModuleRef, Path, SourceId};
use rg_macro_runtime::{ExpansionOrigin, ExpansionParseKind, ExpansionSyntax};
use rg_source::{QueryContext, ReadError};
use rg_tt::TopSubtree;
use rg_workspace::CrateConfig;

use super::{
    ExpanderEvaluation, OwnerDecision, calls::ExpanderBinding, evaluation::Contribution,
    owner::OwnerSyntax,
};
use crate::{ItemSource, build::macros::shared_macro_runtime};

type WrittenContribution = Contribution<Arc<TopSubtree>>;

/// An expander can inspect the entire body. Keep that read inside this query
/// so edits that leave its output and editor inputs unchanged stop here.
#[ajika::query(returns(ref))]
pub(super) fn written_expansion(
    db: &QueryContext<'_>,
    module: ModuleRef,
    source: ItemSource,
    location: SourceId,
    dollar_crate: Option<CrateRef>,
    bindings: Vec<(Path, Option<ExpanderBinding>)>,
) -> ajika::Result<Option<ExpanderEvaluation<WrittenContribution>>> {
    let krate = module.origin.origin_crate();
    let config = CrateConfig::read(db, krate)?;
    let Some(owner) = OwnerSyntax::open(source, location, db, krate, config.edition, None)? else {
        return Ok(Some(ExpanderEvaluation::default()));
    };
    let runtime = shared_macro_runtime(db, krate)?;
    let mut needs_scope = false;
    let result = ExpanderEvaluation::run(
        &owner,
        module,
        dollar_crate,
        true,
        db,
        config.cfg(),
        |path| {
            // An outer attribute can consume `#[derive(D)] fn f() {}`. The
            // item tree only stores derives on structs, enums and unions.
            // If a path wasn't in the header, let the caller look it up in
            // scope. A path we did look up can legitimately be unresolved.
            let Some((_, binding)) = bindings.iter().find(|(name, _)| name == path) else {
                needs_scope = true;
                return Ok(None);
            };
            Ok(binding.clone())
        },
        |id, rule| runtime.expander(id, rule),
        |contribution| {
            let tokens = contribution
                .map_syntax(|syntax| syntax.item_tokens.expect("item expansion keeps its tokens"));
            Some(tokens)
        },
    )
    .map_err(|error| {
        ReadError::query_cause(error.as_ref())
            .unwrap_or_else(|| ajika::Error::application(error.into_boxed_dyn_error()))
    })?;
    Ok((!needs_scope).then_some(result))
}

impl ExpanderEvaluation<WrittenContribution> {
    /// The query keeps the validated tokens, including their origins. Reopen their
    /// syntax only when we need to collect generated items into a new scope.
    pub(super) fn parse(self) -> ExpanderEvaluation {
        let parse = |contribution: WrittenContribution| {
            contribution.map_syntax(|tokens| {
                let (parse, span_map) =
                    ExpansionSyntax::parse_token_tree(&tokens, ExpansionParseKind::Items);
                ExpansionSyntax {
                    origin: ExpansionOrigin::ProcExpander,
                    parse,
                    span_map,
                    item_tokens: Some(tokens),
                    transformed_inputs: Vec::new(),
                }
            })
        };
        ExpanderEvaluation {
            additions: self.additions.into_iter().map(parse).collect(),
            decision: match self.decision {
                OwnerDecision::Keep => OwnerDecision::Keep,
                OwnerDecision::Remove => OwnerDecision::Remove,
                OwnerDecision::Replace(item) => OwnerDecision::Replace(parse(item)),
            },
            inputs: self.inputs,
            has_unresolved_names: self.has_unresolved_names,
        }
    }
}

impl<S> Contribution<S> {
    fn map_syntax<T>(self, map: impl FnOnce(S) -> T) -> Contribution<T> {
        Contribution {
            syntax: map(self.syntax),
            name: self.name,
            defining_crate: self.defining_crate,
            site: self.site,
            macro_input_span: self.macro_input_span,
        }
    }
}
