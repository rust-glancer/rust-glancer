//! Bounds item-macro expansion and reports skipped calls.
//!
//! An invocation stops when its ancestry reaches the recursion limit. Calls from expander output
//! also share a work budget. Once construction settles, collect the skipped calls into a bounded
//! report with one ancestry example per macro identity.

use std::collections::HashMap;

use rg_macro_runtime::ExpansionSyntax;

use super::{
    BangMacroCallState, ItemMacroExpansion, ItemMacroExpansionArena, ItemMacroExpansionId,
    ItemMacroInvocation, MacroCallOrigin,
};
use crate::{MacroExpansionLimitGroup, profile::metric};

// Recursive generated macro calls can otherwise keep the fixed-point loop alive forever. Keep the
// cap high enough for real nested expansions while still bounding broken projects.
// TODO: Honor crate-level `#![recursion_limit]` attributes.
pub(crate) const MAX_MACRO_EXPANSION_DEPTH: usize = 128;

/// Work spent on expander output during one crate build.
///
/// Start a separate budget for each original written call. Calls descended from it share that
/// budget, even when they pass through a declarative macro. Charging for output bytes bounds
/// large expansions. A fixed charge per generated call also bounds batches of tiny calls.
#[derive(Default)]
pub(crate) struct ExpanderWorkBudget {
    spent_by_root: HashMap<ItemMacroExpansionId, usize>,
}

impl ExpanderWorkBudget {
    const WORK_LIMIT: usize = 1024 * 1024;
    const GENERATED_CALL_COST: usize = 4096;

    pub(crate) fn charge_generated_call(
        &mut self,
        expansions: &ItemMacroExpansionArena,
        origin: MacroCallOrigin,
    ) -> bool {
        match origin {
            MacroCallOrigin::Generated { parent_call }
                if expansions[parent_call]
                    .expansion_origin
                    .is_from_proc_expander() =>
            {
                self.charge(expansions, parent_call, Self::GENERATED_CALL_COST)
            }
            _ => true,
        }
    }

    pub(crate) fn charge_output(
        &mut self,
        expansions: &ItemMacroExpansionArena,
        call: ItemMacroExpansionId,
        expansion: &ExpansionSyntax,
    ) -> bool {
        if !expansion.origin.is_from_proc_expander() {
            return true;
        }
        let bytes = u32::from(expansion.parse.syntax_node().text_range().len()) as usize;
        self.charge(expansions, call, bytes)
    }

    fn charge(
        &mut self,
        expansions: &ItemMacroExpansionArena,
        mut call: ItemMacroExpansionId,
        cost: usize,
    ) -> bool {
        while let MacroCallOrigin::Generated { parent_call } = expansions[call].origin {
            call = parent_call;
        }
        // Keep a failed charge in the total so smaller descendants also stop.
        let spent = self.spent_by_root.entry(call).or_default();
        let previous = *spent;
        *spent = spent.saturating_add(cost);
        if *spent <= Self::WORK_LIMIT {
            return true;
        }
        metric::EXPANDER_REJECTED_LIMIT.inc();
        // One large expansion can exhaust the budget for many siblings.
        // Log the first rejection at the original call.
        if previous <= Self::WORK_LIMIT {
            let root = &expansions[call];
            let site = match &root.invocation {
                ItemMacroInvocation::Bang(call) => call.site.call_site,
                ItemMacroInvocation::AttributeOrDerive { site, .. } => *site,
            };
            tracing::debug!(
                root = root.identity(),
                ?site,
                "item expansion work limit reached"
            );
        }
        false
    }
}

/// Bounded diagnostic assembled from invocations stopped by the recursion limit.
///
/// Calls are grouped by macro identity and keep at most one ancestry example per group. This makes
/// the report useful for recursive expansions without making its size follow the token tree or the
/// number of generated calls.
#[derive(Debug, Clone)]
pub(crate) struct PendingMacroExpansionLimitReport {
    pub(crate) groups: Vec<MacroExpansionLimitGroup>,
    pub(crate) omitted_call_count: usize,
}

impl PendingMacroExpansionLimitReport {
    /// Groups recursion-limited calls while consuming the report-wide group budget.
    pub(crate) fn collect(
        expansions: &ItemMacroExpansionArena,
        remaining_groups: &mut usize,
    ) -> Option<Self> {
        let mut groups = Vec::<PendingMacroExpansionLimitGroup>::new();
        let mut group_by_identity = HashMap::<&str, usize>::new();
        let mut omitted_call_count = 0;
        let mut limited_call_count = 0;

        for (call_id, expansion) in expansions.iter_with_ids() {
            let limit_reached = match &expansion.invocation {
                ItemMacroInvocation::Bang(call) => {
                    call.state == BangMacroCallState::RecursionLimitReached
                }
                ItemMacroInvocation::AttributeOrDerive { limit_reached, .. } => *limit_reached,
            };
            if !limit_reached {
                continue;
            }
            limited_call_count += 1;
            let macro_name = expansion.identity();
            let generated = matches!(expansion.origin, MacroCallOrigin::Generated { .. });

            // Repeated calls add counts to one identity. For generated calls, retain the longest
            // ancestry call id because it is usually the most useful explanation of recursion.
            // The chain itself is rendered only after every candidate has been considered.
            if let Some(group_id) = group_by_identity.get(macro_name).copied() {
                let group = &mut groups[group_id];
                group.skipped_call_count += 1;
                if generated {
                    group.generated_call_count += 1;
                    let candidate_depth = Self::visit_ancestry(expansions, call_id, |_| {}).0;
                    if candidate_depth > group.example_depth {
                        group.example_call = call_id;
                        group.example_depth = candidate_depth;
                    }
                } else {
                    group.source_call_count += 1;
                }
                continue;
            }

            // The budget is shared by every affected crate in this build. Once it is exhausted,
            // count unrepresented calls without allocating more rendered groups and chains.
            if *remaining_groups == 0 {
                omitted_call_count += 1;
                continue;
            }
            *remaining_groups -= 1;
            let group_id = groups.len();
            groups.push(PendingMacroExpansionLimitGroup {
                macro_name: macro_name.to_string(),
                skipped_call_count: 1,
                source_call_count: usize::from(!generated),
                generated_call_count: usize::from(generated),
                example_call: call_id,
                example_depth: Self::visit_ancestry(expansions, call_id, |_| {}).0,
            });
            group_by_identity.insert(macro_name, group_id);
        }

        (limited_call_count > 0).then_some(Self {
            groups: groups
                .into_iter()
                .map(|group| group.finish(expansions))
                .collect(),
            omitted_call_count,
        })
    }

    /// Visits one bounded ancestry from leaf to source without allocating rendered identities.
    fn visit_ancestry(
        expansions: &ItemMacroExpansionArena,
        call_id: ItemMacroExpansionId,
        mut visit: impl FnMut(&ItemMacroExpansion),
    ) -> (usize, bool) {
        const MAX_CHAIN_DEPTH: usize = 12;

        let mut depth = 0;
        let mut current = call_id;
        let mut truncated = false;
        while let Some(expansion) = expansions.get(current) {
            visit(expansion);
            depth += 1;
            let MacroCallOrigin::Generated { parent_call } = expansion.origin else {
                break;
            };
            if depth == MAX_CHAIN_DEPTH {
                truncated = true;
                break;
            }
            if parent_call >= current {
                // Generated calls are appended after their parent. Treat malformed ancestry as a
                // boundary rather than risking a diagnostic loop.
                truncated = true;
                break;
            }
            current = parent_call;
        }
        (depth, truncated)
    }
}

/// Allocation-light group state retained while report candidates are still being compared.
struct PendingMacroExpansionLimitGroup {
    macro_name: String,
    skipped_call_count: usize,
    source_call_count: usize,
    generated_call_count: usize,
    example_call: ItemMacroExpansionId,
    example_depth: usize,
}

impl PendingMacroExpansionLimitGroup {
    /// Renders the selected ancestry once, after no later call can replace it.
    fn finish(self, expansions: &ItemMacroExpansionArena) -> MacroExpansionLimitGroup {
        let mut example_chain = Vec::with_capacity(self.example_depth);
        let (_, chain_truncated) = PendingMacroExpansionLimitReport::visit_ancestry(
            expansions,
            self.example_call,
            |expansion| example_chain.push(expansion.identity().to_string()),
        );
        example_chain.reverse();

        MacroExpansionLimitGroup {
            macro_name: self.macro_name,
            skipped_call_count: self.skipped_call_count,
            source_call_count: self.source_call_count,
            generated_call_count: self.generated_call_count,
            example_chain,
            chain_truncated,
        }
    }
}
