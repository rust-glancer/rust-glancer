//! Expands item-shaped declarative macros and builtin derives in their declaration scopes.
//!
//! Module-level expansion is tied to import resolution: a call may need imports to find its
//! definition, and its generated items may add new imports or new macros. This module prepares
//! queued calls, executes expansion jobs, and collects the generated syntax into the caller's module.
//! Member-position calls are retained with their owner and expanded separately on demand.
//!
//! Builtin derives run after imports and declarative expansion have settled. They add only impl
//! headers, so the settled module scopes stay valid and need no further import-resolution passes.
//!
//! Most generated module items can be spliced immediately. A generated `mod child;` still needs
//! its child file, while a generated `include!(...)` needs a real file in the caller's module.
//! For those two source edges during module collection, the collector keeps the corresponding
//! pending operation and emits a source request. The injected loader captures and lowers the file
//! before construction continues the same macro queue.

use std::{collections::HashMap, sync::Arc};

use rg_arena::Arena;
use rg_ir_model::{CrateRef, FileId, LocalDefId, ModuleId, ModuleRef};
use rg_item_tree::{BuiltinMacroItem, ItemTreeRef, MacroUseSelector};
use rg_macro_runtime::{ExpansionOrigin, SharedMacroExpansionRuntime};
use rg_parse::ModuleFileContext;
use rg_source::QueryContext;
use rg_text::Name;
use rg_tt::{Span as TtSpan, TopSubtree};
use wincode::{SchemaRead, SchemaWrite};

pub(crate) use self::expander_item::{ExpanderEvaluation, owner::OwnerSyntax};
pub use self::members::{AssociatedItemInput, AssociatedItemOwner, ExpandedAssociatedItems};
pub(super) use self::{
    attempts::{
        MacroExpansionAttempt, MacroExpansionScan, apply_expansion_attempts,
        collect_expansion_attempts,
    },
    builtin_derive::BuiltinDeriveExpansion,
    expand::expand_expansion_attempts,
    expander_item::{ExpanderItem, ExpanderItemKind, ExpanderItems},
    generated::{
        GeneratedOrigin, PendingGeneratedModule, PendingInclude, apply_pending_macro_source_files,
    },
    limits::{ExpanderWorkBudget, MAX_MACRO_EXPANSION_DEPTH, PendingMacroExpansionLimitReport},
    textual_scope::TextualMacroScopes,
};
use crate::{ItemSource, macro_copies::ForwardedMacroInputs};

mod attempts;
mod builtin_derive;
mod cfg_select;
mod expand;
mod expander_inputs;
mod expander_item;
mod generated;
mod generated_tree;
mod limits;
mod members;
mod resolve;
mod textual_scope;

/// Share one macro cache across this crate's item and member queries during one Ajika operation.
/// The crate argument groups callers even though constructing the runtime needs no input reads.
/// Each caller still resolves its macro and observes the definition before using the cache.
///
/// `transient` releases the cache at operation end. Compiled macros are keyed by definition ID,
/// so keeping them across source revisions could reuse a body changed by an edit. `returns(ref)`
/// borrows that shared runtime from the operation, including when owners expand in parallel.
#[ajika::query(transient, returns(ref))]
fn shared_macro_runtime(
    db: &QueryContext<'_>,
    krate: CrateRef,
) -> ajika::Result<SharedMacroExpansionRuntime> {
    let _ = (db, krate);
    Ok(SharedMacroExpansionRuntime::new())
}

rg_arena::arena_id!(
    /// One item macro invocation recorded during a crate build.
    pub(super) ItemMacroExpansionId
);

pub(super) type ItemMacroExpansionArena = Arena<ItemMacroExpansionId, ItemMacroExpansion>;

#[derive(Debug, Clone)]
pub(super) struct ItemMacroExpansion {
    pub(super) invocation: ItemMacroInvocation,
    pub(super) origin: MacroCallOrigin,
    pub(super) expansion_origin: ExpansionOrigin,
}

impl ItemMacroExpansion {
    fn identity(&self) -> &str {
        match &self.invocation {
            ItemMacroInvocation::Bang(call) => call.site.identity(),
            ItemMacroInvocation::AttributeOrDerive { name, .. } => name,
        }
    }
}

/// Both kinds of invocation can be the parent of generated calls. Only a bang call
/// carries arguments, lookup state, and proof of which tokens are safe to rename.
#[derive(Debug, Clone)]
#[expect(
    clippy::large_enum_variant,
    reason = "Keep the common bang call inline in this build-only arena"
)]
pub(super) enum ItemMacroInvocation {
    Bang(BangMacroCall),
    AttributeOrDerive {
        name: String,
        site: TtSpan,
        limit_reached: bool,
    },
}

#[derive(Debug, Clone)]
pub(super) struct BangMacroCall {
    pub(super) site: MacroCallSite,
    pub(super) state: BangMacroCallState,
    pub(super) has_copy_coverage: bool,
}

/// Says whether an invocation came from source or from another expansion.
///
/// A generated call points back to its parent in the append-only expansion arena. Following those
/// links gives us the expansion chain for limits and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MacroCallOrigin {
    Source,
    Generated { parent_call: ItemMacroExpansionId },
}

impl MacroCallOrigin {
    pub(super) fn expansion_origin(self, expansions: &ItemMacroExpansionArena) -> ExpansionOrigin {
        match self {
            Self::Source => ExpansionOrigin::Rust,
            Self::Generated { parent_call } => expansions[parent_call].expansion_origin,
        }
    }

    /// Retries and siblings do not consume the recursion allowance. Walk the parents
    /// of this invocation so each independent expansion gets its own depth limit.
    pub(super) fn reaches_recursion_limit(mut self, expansions: &ItemMacroExpansionArena) -> bool {
        for _ in 0..MAX_MACRO_EXPANSION_DEPTH {
            let Self::Generated { parent_call } = self else {
                return false;
            };
            self = expansions[parent_call].origin;
        }
        true
    }
}

/// Worklist state for an item-shaped macro call seen during def-map construction.
///
/// Scheduling only needs to know when a call can be attempted again. Profiling records expansion
/// results separately; successful, failed, and skipped calls all finish their work in this queue.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BangMacroCallState {
    /// The call has not yet been attempted.
    Pending,
    /// Lookup failed; retry only after imports have been refreshed.
    WaitingForImports,
    /// This invocation's ancestry reached the recursion limit. Keep the reason until the bounded
    /// diagnostic is assembled; unrelated pending calls may still resolve and expand.
    RecursionLimitReached,
    /// No further attempt is needed, including when source loading owns the remaining collection.
    Complete,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(crate) struct MacroDefinitionRecord {
    pub(super) order: ItemOrder,
}

/// Legacy `#[macro_use] extern crate ...` request used by unqualified macro fallback lookup.
///
/// We intentionally model this as a small compatibility bridge: exported root macros from the
/// source crate are consulted only after textual and ordinary module-scope lookup fail. That covers
/// the common legacy dependency pattern without turning the current macro engine into a full Rust
/// 2015 macro prelude model.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct MacroUseImport {
    pub source: ItemSource,
    pub module: ModuleId,
    pub source_module: ModuleRef,
    pub selector: MacroUseSelector,
    pub(super) order: ItemOrder,
}

/// Textual visibility retained after module scopes have settled.
///
/// A member macro is expanded only when its trait or impl is requested. It must still see the
/// definition preceding the owner, even if another `macro_rules!` with that name appears later.
/// This stores visibility and order, not compiled macros. Definition reads still go through the
/// consuming query so a changed macro body invalidates the members that used it.
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct MacroScopeData {
    pub(crate) macro_definitions: HashMap<LocalDefId, MacroDefinitionRecord>,
    pub(crate) textual_macro_scopes: TextualMacroScopes,
    pub macro_use_imports: Vec<MacroUseImport>,
}

/// One queued item-shaped macro call plus the call-site state needed after ItemTree lowering.
///
/// `module` supplies the scope used to resolve the call and collect its output. The
/// `module_file_context` also follows the caller: a macro imported from another crate must still
/// resolve a generated `mod child;` next to the invocation, not next to its definition.
#[derive(Debug, Clone)]
pub(super) struct MacroCallSite {
    pub(super) module: ModuleId,
    pub(super) source: ItemTreeRef,
    pub(super) path: Option<String>,
    pub(super) callee: Option<Name>,
    pub(super) args: Option<TopSubtree>,
    pub(super) builtin: Option<BuiltinMacroItem>,
    /// Crate bound to a leading `$crate` token in the callee path.
    pub(super) path_crate: Option<CrateRef>,
    /// Fallback for `$crate` in the enclosing expansion's syntax. Selecting a cfg arm
    /// keeps that context because its tokens come from the invocation.
    pub(super) enclosing_dollar_crate: Option<CrateRef>,
    pub(super) file_id: FileId,
    pub(super) call_site: TtSpan,
    pub(super) forwarding: Option<ForwardedMacroInputs>,
    pub(super) order: ItemOrder,
    /// Logical filesystem base inherited by declarations emitted from this call.
    pub(super) module_file_context: Arc<ModuleFileContext>,
}

impl MacroCallSite {
    fn identity(&self) -> &str {
        self.path
            .as_deref()
            .or_else(|| self.callee.as_ref().map(Name::as_str))
            .unwrap_or("<unknown>")
    }
}

/// Source order that also leaves room for nested expansion output.
/// A call at `[2]` gives its children orders `[2, 0]`, `[2, 1]`, and so on. They all sort before
/// the next written item at `[3]`. Retaining this path lets deferred calls apply textual macro
/// visibility at their original position, without needing source offsets.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, SchemaRead, SchemaWrite)]
pub(crate) struct ItemOrder(Vec<usize>);

impl ItemOrder {
    pub(super) fn real(index: usize) -> Self {
        Self(vec![index])
    }

    pub(super) fn generated_child(&self, index: usize) -> Self {
        let mut order = self.0.clone();
        order.push(index);
        Self(order)
    }
}
