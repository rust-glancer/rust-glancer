//! Prepares expansion syntax and completes source-file requests for declaration collection.
//!
//! Parsed expansion payloads enter the shared collector with generated source identities. Loaded
//! includes and child modules enter that same collector with real ItemTree identities. This module
//! retains only the pending operation needed between requesting a real file and collecting it.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use rg_ir_model::{CrateRef, FileId, ModuleId};
use rg_item_tree::{ItemTreeRef, ItemTrees};
use rg_macro_runtime::ExpansionSyntax;
use rg_parse::ModuleFileContext;
use rg_tt::Span as TtSpan;

use super::{
    ItemMacroExpansionId, ItemMacroInvocation, ItemOrder, MacroCallOrigin, MacroCallSite,
    generated_tree::GeneratedSourceLowering,
};
use crate::{
    ItemSource, MacroSourceFileRequest,
    build::{
        MacroSourceFileResolution, MacroSourceFileResolutions, collect::DeclarationCollector,
        crates::CrateBuilder,
    },
    macro_copies::ForwardedMacroInputs,
    profile::metric,
};

/// Call-site identity used for every item produced by one macro expansion.
///
/// Module-file context stays call-site-relative: an out-of-line child module belongs beside the
/// invocation rather than the macro definition.
#[derive(Debug, Clone)]
pub(crate) struct GeneratedOrigin {
    pub(crate) module: ModuleId,
    pub(crate) source: ItemTreeRef,
    pub(crate) file_id: FileId,
    pub(crate) call_site: TtSpan,
    pub(crate) macro_input_span: Option<TtSpan>,
    pub(crate) forwarding: Option<ForwardedMacroInputs>,
    pub(crate) order: ItemOrder,
    pub(crate) dollar_crate: Option<CrateRef>,
    pub(crate) parent_call: ItemMacroExpansionId,
    pub(crate) module_file_context: Arc<ModuleFileContext>,
}

impl GeneratedOrigin {
    pub(crate) fn for_call(
        parent_call: ItemMacroExpansionId,
        call: &MacroCallSite,
        dollar_crate: Option<CrateRef>,
    ) -> Self {
        Self {
            module: call.module,
            source: call.source,
            file_id: call.file_id,
            call_site: call.call_site,
            macro_input_span: None,
            forwarding: call.forwarding.clone(),
            order: call.order.clone(),
            dollar_crate,
            parent_call,
            module_file_context: Arc::clone(&call.module_file_context),
        }
    }

    /// Lower one parsed expansion into transient item data, then collect it like written items.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn collect_syntax(
        self,
        state: &mut CrateBuilder,
        package: &ItemTrees,
        resolutions: &MacroSourceFileResolutions,
        expansion: ExpansionSyntax,
        macro_name: Option<&str>,
    ) -> Result<bool> {
        let timer = metric::TIMING_PARSE_GENERATED_SOURCES.start_timer();
        // Collection needs parsed declarations. Extra checks on literals and function bodies
        // belong to diagnostics; they should not reject the expansion's declarations.
        let expansion_origin = expansion.origin;
        if !state.expander_budget.charge_output(
            &state.macro_expansions,
            self.parent_call,
            &expansion,
        ) {
            return Ok(false);
        }
        let errors = expansion.parse.parse_errors();
        timer.finish();
        if !errors.is_empty() {
            let name = macro_name.unwrap_or("<unknown>");
            metric::MACRO_CALLS_FAILED.inc();
            metric::GENERATED_SOURCE_PARSE_FAILURES.inc();
            metric::FAILED_PARSE_BY_NAME.inc(name);
            anyhow::bail!("macro expansion syntax has errors: {errors:?}");
        }
        metric::GENERATED_SOURCES_PARSED.inc();
        let source = GeneratedSourceLowering::lower(
            self.source,
            self.file_id,
            self.call_site,
            self.macro_input_span,
            self.dollar_crate,
            expansion,
            self.forwarding.as_ref(),
            state.expander_items.may_have_expanders,
        )
        .context("lower macro expansion declarations")?;
        let source = state.generated_items.alloc_source(source);
        if let ItemMacroInvocation::Bang(call) =
            &mut state.macro_expansions[self.parent_call].invocation
        {
            call.has_copy_coverage = !expansion_origin.is_from_proc_expander();
        }
        let timer = metric::TIMING_COLLECT_GENERATED_ITEMS.start_timer();
        let result = DeclarationCollector::new(
            state,
            package,
            resolutions,
            MacroCallOrigin::Generated {
                parent_call: self.parent_call,
            },
            self.dollar_crate,
        )
        .collect_expansion(self, source);
        timer.finish();
        result
    }
}

/// Pending collection for one generated out-of-line module whose real file is project-owned.
///
/// The `mod` declaration is already retained as an item. Its ID and the call site's module
/// context are enough to finish collection once the file is available.
#[derive(Debug, Clone)]
pub(crate) struct PendingGeneratedModule {
    pub(crate) request: MacroSourceFileRequest,
    pub(crate) parent_module: ModuleId,
    pub(crate) source: ItemSource,
    pub(crate) order: ItemOrder,
    pub(crate) module_file_context: Arc<ModuleFileContext>,
    pub(crate) origin: MacroCallOrigin,
}

/// Pending collection for a builtin `include!` that named a file we have yet to acquire.
///
/// The macro directive is complete. This pending operation owns the remaining file collection.
/// The origin retains ancestry for nested macros and the module receiving the loaded items.
#[derive(Debug, Clone)]
pub(crate) struct PendingInclude {
    pub(super) request: MacroSourceFileRequest,
    pub(super) origin: GeneratedOrigin,
}

/// Collect each answered module or include without replaying its surrounding expansion.
pub(crate) fn apply_pending_macro_source_files(
    package: &ItemTrees,
    state: &mut CrateBuilder,
    resolutions: &MacroSourceFileResolutions,
) -> Result<()> {
    let pending = std::mem::take(&mut state.pending_generated_modules);
    for pending in pending {
        match resolutions
            .get(&pending.request)
            .expect("pending module request should be answered")
        {
            MacroSourceFileResolution::Missing | MacroSourceFileResolution::Module { .. } => {
                // File contents use their own crate for `$crate`, even when the module
                // declaration came from a macro expansion.
                DeclarationCollector::new(state, package, resolutions, pending.origin, None)
                    .collect_pending_module(pending)?;
            }
            MacroSourceFileResolution::Include { .. } => {
                unreachable!("module request received an include answer")
            }
        }
    }
    let pending = std::mem::take(&mut state.pending_includes);
    for pending in pending {
        match resolutions
            .get(&pending.request)
            .expect("pending include request should be answered")
        {
            MacroSourceFileResolution::Missing => {}
            MacroSourceFileResolution::Include { file_id } => {
                // Collection failure finishes this include just as it does an ordinary
                // expansion. Source loading has answered the request, so there is no retry.
                let _ = DeclarationCollector::new(
                    state,
                    package,
                    resolutions,
                    MacroCallOrigin::Generated {
                        parent_call: pending.origin.parent_call,
                    },
                    None,
                )
                .collect_file(
                    pending.origin.module,
                    *file_id,
                    pending.origin.order,
                    pending.origin.module_file_context,
                );
            }
            MacroSourceFileResolution::Module { .. } => {
                unreachable!("include request received a module answer")
            }
        }
    }
    Ok(())
}
