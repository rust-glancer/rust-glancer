//! Expand resolved attribute and derive exports while collecting their owner's module.
//! A replacement enters the ordinary generated-item collector. Forwarding keeps the
//! written declaration and its body identity, even when several attributes observe it.

use std::sync::Arc;

use anyhow::Result;
use rg_ir_model::{CrateRef, ModuleId, ModuleRef, ProcMacroKind};
use rg_item_tree::{ItemKind, ItemNode, ItemTreeRef};
use rg_macro_runtime::MacroExpansionRuntime;
use rg_parse::ModuleFileContext;
use rg_source::QueryContext;

pub(crate) use self::evaluation::ExpanderEvaluation;
use self::{evaluation::Contribution, owner::OwnerSyntax};
use super::{GeneratedOrigin, ItemOrder, MacroCallOrigin, attribute_definition};
use crate::{
    CrateResolutionEnv, ItemSource, ItemSourceKind, MacroDefinitionEnv,
    build::{
        MacroSourceFileResolutions, collect::DeclarationCollector, crates::CrateBuilder,
        resolution_env::BuildResolutionEnv, target::TargetCrateSources,
    },
};

mod evaluation;
pub(super) mod owner;
mod reads;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExpanderItemKind {
    /// Only publish the written declaration if no attribute replaces it.
    Attribute,
    /// The written declaration is already visible. A derive adds items alongside it.
    Derive,
}

pub(crate) struct ExpanderItem {
    pub(crate) module: ModuleId,
    pub(crate) source: ItemSource,
    pub(crate) order: ItemOrder,
    pub(crate) context: Arc<ModuleFileContext>,
    pub(crate) origin: MacroCallOrigin,
    pub(crate) dollar_crate: Option<CrateRef>,
    pub(crate) kind: ExpanderItemKind,
}

impl ExpanderItem {
    /// Try the owner's expanders against the current scope without collecting their output.
    pub(crate) fn evaluate<E: CrateResolutionEnv + MacroDefinitionEnv>(
        &self,
        db: &QueryContext<'_>,
        dependencies: &E,
        state: &CrateBuilder,
        node: &ItemNode,
        runtime: &mut MacroExpansionRuntime,
    ) -> Result<ExpanderEvaluation> {
        let env = BuildResolutionEnv::new(dependencies, state);
        let module = ModuleRef::krate(state.crate_ref, self.module);
        let cfg = state.cfg_evaluator();

        // Derive-only owners are already in scope. Open their syntax only if at least one
        // active derive has an expander, but keep track of names that could resolve later.
        if self.kind == ExpanderItemKind::Derive {
            let calls = match &node.kind {
                ItemKind::Struct(item) => &item.derives.calls,
                ItemKind::Enum(item) => &item.derives.calls,
                _ => return Ok(ExpanderEvaluation::default()),
            };
            let mut has_expander = false;
            let mut evaluation = ExpanderEvaluation::default();
            for call in calls {
                if call
                    .predicate
                    .as_ref()
                    .is_some_and(|p| !cfg.is_predicate_enabled(p))
                {
                    continue;
                }
                if let Some(def) = attribute_definition(&env, module, &call.path)? {
                    has_expander |= def
                        .expander_definition(db)?
                        .is_some_and(|m| m.kind == ProcMacroKind::Derive);
                } else {
                    evaluation.has_unresolved_names = true;
                }
            }
            if !has_expander {
                return Ok(evaluation);
            }
        }

        let generated = match self.source.kind {
            ItemSourceKind::Generated(id) => state
                .generated_items
                .source(id.source())
                .and_then(|data| data.expansion.as_ref()),
            _ => None,
        };
        let Some(owner) = OwnerSyntax::open(
            self.source,
            node.location,
            db,
            state.crate_ref,
            state.edition,
            generated,
        )?
        else {
            return Ok(ExpanderEvaluation::default());
        };
        ExpanderEvaluation::run(
            &owner,
            module,
            self.dollar_crate,
            self.kind == ExpanderItemKind::Attribute,
            db,
            cfg,
            |path| attribute_definition(&env, module, path),
            |id, expander, input, site| {
                runtime.expand_proc_macro(id, expander, input, site, Some(cfg))
            },
        )
    }

    /// Apply any usable output and retain the written owner if no replacement could be collected.
    pub(crate) fn apply(
        &self,
        state: &mut CrateBuilder,
        sources: &TargetCrateSources<'_>,
        resolutions: &MacroSourceFileResolutions,
        origin_source: ItemTreeRef,
        mut evaluation: ExpanderEvaluation,
    ) -> Result<bool> {
        let replaced = if let Some(replacement) = evaluation.replacement.take() {
            self.collect(state, sources, resolutions, origin_source, replacement)?
        } else {
            false
        };
        let mut changed = replaced;
        let keep_written_item = !replaced;
        evaluation.record_inputs(self.source, &mut state.generated_items, keep_written_item);
        if self.kind == ExpanderItemKind::Attribute && keep_written_item {
            DeclarationCollector::new(
                state,
                sources.trees(),
                resolutions,
                self.origin,
                self.dollar_crate,
            )
            .collect_expander_owner(self)?;
            changed = true;
        }
        for generated in evaluation.additions {
            changed |= self.collect(state, sources, resolutions, origin_source, generated)?;
        }
        Ok(changed)
    }

    fn collect(
        &self,
        state: &mut CrateBuilder,
        sources: &TargetCrateSources<'_>,
        resolutions: &MacroSourceFileResolutions,
        source: ItemTreeRef,
        contribution: Contribution,
    ) -> Result<bool> {
        let Some(parent_call) =
            state.record_expander_output(contribution.name.clone(), contribution.site, self.origin)
        else {
            return Ok(false);
        };
        GeneratedOrigin {
            module: self.module,
            source,
            file_id: self.source.file_id,
            call_site: contribution.site,
            forwarding: None,
            order: self.order.clone(),
            dollar_crate: Some(contribution.defining_crate),
            parent_call,
            module_file_context: Arc::clone(&self.context),
        }
        .collect_syntax(
            state,
            sources.trees(),
            resolutions,
            contribution.syntax,
            Some(&contribution.name),
        )
    }
}
