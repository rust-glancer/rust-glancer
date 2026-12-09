//! Turns pending macro directives into executable expansion attempts.
//!
//! Scope construction repeatedly asks this module to inspect macro calls against the current
//! scope snapshot, prepare any expansion work that can run outside the collector, and apply the
//! generated syntax back into mutable crate state.

use std::sync::Arc;

use anyhow::Context as _;
use rg_ir_model::{FileId, Path};
use rg_item_tree::{
    BuiltinMacroItem, BuiltinMacroKind, IncludePathExpression, ItemTreeId, ItemTrees,
};
use rg_macro_runtime::{
    ExpansionParseKind, ExpansionSyntax, MacroCompileRecord, MacroExpandRecord,
    MacroExpansionRequest, MacroExpansionRuntime, PendingMacroExpansion, PreparedMacroExpansion,
};

use super::{
    BangMacroCallState, ItemMacroInvocation, MacroCallSite,
    cfg_select::SelectedCfgArm,
    generated::{GeneratedOrigin, PendingInclude},
    resolve::ItemMacroResolver,
};
use crate::{
    CrateResolutionEnv, MacroDefinitionEnv, MacroSourceFileRequest,
    build::{
        MacroSourceFileResolution, MacroSourceFileResolutions, collect::DeclarationCollector,
        crates::CrateBuilder,
    },
    profile::metric,
};

/// Selects which part of the macro worklist one expansion pass should inspect.
#[derive(Debug, Clone, Copy)]
pub(crate) enum MacroExpansionScan {
    AllPending,
    NewCallsSince(usize),
}

impl MacroExpansionScan {
    fn start(self) -> usize {
        match self {
            Self::AllPending => 0,
            Self::NewCallsSince(count) => count,
        }
    }
}

/// Resolves pending macro calls into concrete attempts for the current scope snapshot.
pub(crate) fn collect_expansion_attempts<E>(
    db: &rg_source::QueryContext<'_>,
    env: &E,
    state: &CrateBuilder,
    scan: MacroExpansionScan,
    runtime: &mut MacroExpansionRuntime,
    macro_source_file_resolutions: &MacroSourceFileResolutions,
) -> anyhow::Result<Vec<MacroExpansionAttempt>>
where
    E: CrateResolutionEnv + MacroDefinitionEnv,
{
    let mut attempts = Vec::new();

    // A generated expansion pass only needs to inspect calls appended after the cursor.
    // Existing unresolved calls are revisited after imports have been refreshed.
    for (call_id, expansion) in state.macro_expansions.iter().enumerate().skip(scan.start()) {
        let ItemMacroInvocation::Bang(call) = &expansion.invocation else {
            continue;
        };
        match call.state {
            BangMacroCallState::Pending => {}
            BangMacroCallState::WaitingForImports
                if matches!(scan, MacroExpansionScan::AllPending) => {}
            BangMacroCallState::WaitingForImports
            | BangMacroCallState::Complete
            | BangMacroCallState::RecursionLimitReached => {
                continue;
            }
        }

        let attempt = MacroExpansionAttempt::for_call(
            db,
            env,
            runtime,
            state,
            call_id,
            &call.site,
            macro_source_file_resolutions,
        )
        .with_context(|| {
            format!(
                "while attempting to inspect macro call in {}",
                state.crate_name
            )
        })?;
        attempts.push(attempt);
    }
    Ok(attempts)
}

/// Apply expansion results to the active builder and return whether declaration facts were added.
///
/// Includes defer collection until the target has captured and lowered their source.
pub(crate) fn apply_expansion_attempts(
    package: &ItemTrees,
    state: &mut CrateBuilder,
    attempts: Vec<MacroExpansionAttempt>,
    macro_source_file_resolutions: &MacroSourceFileResolutions,
) -> bool {
    let mut changed = false;

    for attempt in attempts {
        state
            .generated_items
            .expander_inputs
            .notes
            .extend(attempt.notes);
        // Only lookup misses need another attempt. Collection failures finish the call too.
        // A deferred include hands its remaining work to source loading, which completes the
        // pending operation before the next scan without resolving this call again.
        let expansion = &mut state.macro_expansions[attempt.call_id];
        let ItemMacroInvocation::Bang(call) = &mut expansion.invocation else {
            unreachable!("only bang calls are scheduled for expansion")
        };
        // The selected arm is read as written syntax. Calls inside it have their own
        // provenance and the surrounding builtin does not reinterpret their tokens.
        if let MacroExpansionAttemptOutcome::Generated(syntax) = &attempt.outcome {
            expansion.expansion_origin = syntax.origin;
        }
        call.has_copy_coverage = !expansion.expansion_origin.is_from_proc_expander()
            && matches!(
                attempt.outcome,
                MacroExpansionAttemptOutcome::ItemTreeFragment { .. }
            );
        call.state = match &attempt.outcome {
            MacroExpansionAttemptOutcome::WaitingForImports => {
                BangMacroCallState::WaitingForImports
            }
            MacroExpansionAttemptOutcome::RecursionLimitReached => {
                BangMacroCallState::RecursionLimitReached
            }
            _ => BangMacroCallState::Complete,
        };

        let syntax = match attempt.outcome {
            MacroExpansionAttemptOutcome::Complete
            | MacroExpansionAttemptOutcome::WaitingForImports
            | MacroExpansionAttemptOutcome::RecursionLimitReached => {
                continue;
            }
            MacroExpansionAttemptOutcome::Generated(source) => source,
            MacroExpansionAttemptOutcome::NeedsMacroIncludeFile(request) => {
                state.macro_source_file_requests.push(request.clone());
                state.pending_includes.push(PendingInclude {
                    request,
                    origin: attempt.origin,
                });
                continue;
            }
            MacroExpansionAttemptOutcome::ItemTreeFile(file_id) => {
                let collected = DeclarationCollector::new(
                    state,
                    package,
                    macro_source_file_resolutions,
                    super::MacroCallOrigin::Generated {
                        parent_call: attempt.call_id,
                    },
                    None,
                )
                .collect_file(
                    attempt.origin.module,
                    file_id,
                    attempt.origin.order,
                    attempt.origin.module_file_context,
                );
                if let Ok(collected) = collected {
                    changed |= collected;
                }
                continue;
            }
            MacroExpansionAttemptOutcome::ItemTreeFragment { file_id, items } => {
                let collected = DeclarationCollector::new(
                    state,
                    package,
                    macro_source_file_resolutions,
                    super::MacroCallOrigin::Generated {
                        parent_call: attempt.call_id,
                    },
                    None,
                )
                .collect_fragment(
                    attempt.origin.module,
                    file_id,
                    &items,
                    attempt.origin.order,
                    attempt.origin.module_file_context,
                );
                if let Ok(collected) = collected {
                    changed |= collected;
                }
                continue;
            }
            MacroExpansionAttemptOutcome::PendingExpansion(_) => {
                unreachable!("macro expansion work should be executed before generated apply");
            }
        };
        let macro_name = attempt.macro_name;
        // Generated items use ordinary item lowering so later stages can read their declarations
        // and source references in the same way as source-written items.
        let collected = attempt.origin.collect_syntax(
            state,
            package,
            macro_source_file_resolutions,
            syntax,
            macro_name.as_deref(),
        );
        if let Ok(collected) = collected {
            changed |= collected;
        }
    }

    changed
}

/// One inspected macro directive and the work or output still to apply.
pub(crate) struct MacroExpansionAttempt {
    notes: Vec<crate::ExpanderInputNote>,
    call_id: usize,
    macro_name: Option<String>,
    origin: GeneratedOrigin,
    outcome: MacroExpansionAttemptOutcome,
}

impl MacroExpansionAttempt {
    /// The call's shape or macro kind cannot contribute DefMap items.
    fn skipped(call_id: usize, call: &MacroCallSite) -> Self {
        Self::new(
            call_id,
            call,
            call.path
                .clone()
                .or_else(|| call.callee.as_ref().map(ToString::to_string)),
            MacroExpansionAttemptOutcome::Complete,
            MacroExpansionAttemptRecord::Skipped,
        )
    }

    /// Resolves an include after confirming the call names the builtin.
    ///
    /// Written calls already carry the path expression. Expanded calls recover it from tokens.
    /// Both use the same host source boundary to obtain the file in the invocation's context.
    fn include_file(
        call_id: usize,
        call: &MacroCallSite,
        state: &CrateBuilder,
        path_text: &str,
        macro_source_file_resolutions: &MacroSourceFileResolutions,
    ) -> Self {
        let path = match call.builtin.as_ref() {
            Some(BuiltinMacroItem::Include { path }) => path.clone(),
            _ => {
                let Some(path) = call.args.as_ref().and_then(|arguments| {
                    IncludePathExpression::from_macro_arguments(arguments, state.edition)
                }) else {
                    return Self::skipped(call_id, call);
                };
                path
            }
        };
        let request = MacroSourceFileRequest::Include {
            origin_file: call.file_id,
            module_file_context: Arc::clone(&call.module_file_context),
            path,
        };

        let (outcome, record) = match macro_source_file_resolutions.get(&request) {
            None => (
                MacroExpansionAttemptOutcome::NeedsMacroIncludeFile(request),
                MacroExpansionAttemptRecord::SourceRequested,
            ),
            Some(MacroSourceFileResolution::Missing) => (
                MacroExpansionAttemptOutcome::Complete,
                MacroExpansionAttemptRecord::BuiltinFailed,
            ),
            Some(MacroSourceFileResolution::Include { file_id }) => (
                MacroExpansionAttemptOutcome::ItemTreeFile(*file_id),
                MacroExpansionAttemptRecord::BuiltinExpanded,
            ),
            Some(MacroSourceFileResolution::Module { .. }) => {
                unreachable!("macro include-file request received a module resolution")
            }
        };

        Self::new(call_id, call, Some(path_text.to_string()), outcome, record)
    }

    /// Builtin `cfg_select!` chooses one item stream using the crate's cfg environment.
    fn cfg_select(
        call_id: usize,
        call: &MacroCallSite,
        state: &CrateBuilder,
        path_text: &str,
    ) -> Self {
        let arm = call.args.as_ref().and_then(|args| {
            SelectedCfgArm::select(
                call.builtin.as_ref(),
                args,
                state.cfg_evaluator(),
                state.macro_expansions[call_id].expansion_origin,
            )
        });
        let (outcome, record) = match arm {
            Some(SelectedCfgArm::Lowered(items)) => (
                MacroExpansionAttemptOutcome::ItemTreeFragment {
                    file_id: call.file_id,
                    items: items.to_vec(),
                },
                MacroExpansionAttemptRecord::BuiltinExpanded,
            ),
            Some(SelectedCfgArm::Generated(syntax)) => (
                MacroExpansionAttemptOutcome::Generated(syntax),
                MacroExpansionAttemptRecord::BuiltinExpanded,
            ),
            None => (
                MacroExpansionAttemptOutcome::Complete,
                MacroExpansionAttemptRecord::BuiltinFailed,
            ),
        };

        let mut attempt = Self::new(call_id, call, Some(path_text.to_string()), outcome, record);
        // Selecting an arm preserves the enclosing expansion's context.
        attempt.origin.dollar_crate = call.enclosing_dollar_crate;
        attempt
    }

    /// Record preparation accounting and anchor generated items at the original call site.
    fn new(
        call_id: usize,
        call: &MacroCallSite,
        macro_name: Option<String>,
        outcome: MacroExpansionAttemptOutcome,
        record: MacroExpansionAttemptRecord,
    ) -> Self {
        record.record(macro_name.as_deref().unwrap_or("<unknown>"));
        Self {
            notes: Vec::new(),
            call_id,
            macro_name,
            origin: GeneratedOrigin::for_call(call_id, call, None),
            outcome,
        }
    }

    fn for_call<E>(
        db: &rg_source::QueryContext<'_>,
        env: &E,
        runtime: &mut MacroExpansionRuntime,
        state: &CrateBuilder,
        call_id: usize,
        call: &MacroCallSite,
        macro_source_file_resolutions: &MacroSourceFileResolutions,
    ) -> anyhow::Result<Self>
    where
        E: CrateResolutionEnv + MacroDefinitionEnv,
    {
        // First normalize the syntactic call into a path and argument list. Calls that are not
        // item-shaped macro invocations are marked done so the worklist can move on.
        let Some(path_text) = call.path.as_deref().or(call.callee.as_deref()) else {
            return Ok(Self::skipped(call_id, call));
        };
        let Some(args) = call.args.as_ref() else {
            return Ok(Self::skipped(call_id, call));
        };
        let Some(path) =
            Path::from_text(path_text, call.path_crate.or(call.enclosing_dollar_crate))
        else {
            return Ok(Self::skipped(call_id, call));
        };

        // Then resolve against the current scope snapshot. Unresolved user macros can be retried;
        // compiler builtins are handled only after resolution identifies a builtin definition.
        let resolver = ItemMacroResolver::new(env, state.crate_ref, &state.macro_scopes);
        let Some(resolved) = resolver.resolve(call.module, &call.order, &path)? else {
            return Ok(Self::new(
                call_id,
                call,
                Some(path_text.to_string()),
                MacroExpansionAttemptOutcome::WaitingForImports,
                MacroExpansionAttemptRecord::Unresolved,
            ));
        };

        // Stop only calls that would expand items. A lookup miss still waits for imports, while
        // unsupported macros finish through their ordinary handling below.
        let expander_def = resolved.definition.expander_definition(db)?;
        let expands_items = (!resolved.definition.is_proc_macro() || expander_def.is_some())
            && matches!(
                resolved.definition.data.builtin,
                None | Some(BuiltinMacroKind::Include | BuiltinMacroKind::CfgSelect)
            );
        if expands_items
            && state.macro_expansions[call_id]
                .origin
                .reaches_recursion_limit(&state.macro_expansions)
        {
            return Ok(Self::new(
                call_id,
                call,
                Some(path_text.to_string()),
                MacroExpansionAttemptOutcome::RecursionLimitReached,
                MacroExpansionAttemptRecord::RecursionLimitReached,
            ));
        }

        if state.macro_expansions[call_id]
            .expansion_origin
            .is_from_proc_expander()
            && resolved.definition.data.builtin == Some(BuiltinMacroKind::Include)
        {
            return Ok(Self::skipped(call_id, call));
        }
        if let Some(kind) = resolved.definition.data.builtin {
            return Ok(Self::builtin(
                kind,
                call_id,
                call,
                state,
                path_text,
                macro_source_file_resolutions,
            ));
        }
        if let Some(expander_def) = expander_def {
            let expanded = runtime.expand_proc_macro(
                resolved.definition.def_ref,
                &expander_def,
                rg_proc_macro_expander::ExpanderInput::Function(args),
                call.call_site,
                Some(state.cfg_evaluator()),
            );
            let (syntax, notes) = if let Some(mut result) = expanded {
                let notes = crate::ExpanderInputNote::item_notes(
                    db,
                    rg_ir_model::ModuleRef::krate(state.crate_ref, call.module),
                    call.call_site,
                    call.forwarding.as_ref(),
                    resolved.definition.def_ref,
                    std::mem::take(&mut result.notes),
                )?;
                (result.syntax(ExpansionParseKind::Items), notes)
            } else {
                (None, Vec::new())
            };
            let mut attempt = Self::new(
                call_id,
                call,
                Some(path_text.to_owned()),
                syntax.map_or(
                    MacroExpansionAttemptOutcome::Complete,
                    MacroExpansionAttemptOutcome::Generated,
                ),
                MacroExpansionAttemptRecord::Expander,
            );
            attempt.notes = notes;
            attempt.origin.dollar_crate = Some(resolved.definition.data.dollar_crate);
            return Ok(attempt);
        }
        if resolved.definition.is_proc_macro() {
            // Keep the macro visible for lookup. With no matching expander, later import
            // waves would only retry the same call.
            return Ok(Self::skipped(call_id, call));
        }

        // Finally hand the resolved definition and call tokens to the runtime. Def-map keeps the
        // visibility policy, while the runtime owns compilation, expansion caching, and pending
        // worker-pool jobs.
        let prepared_expansion = runtime.prepare_expansion(MacroExpansionRequest {
            expansion_origin: state.macro_expansions[call_id].expansion_origin,
            def_ref: resolved.definition.def_ref,
            definition: resolved
                .definition
                .declarative_definition()
                .expect("non-declarative macro returned after explicit dispatch"),
            path_text,
            args,
            call_site: call.call_site,
            parse_kind: ExpansionParseKind::Items,
        });
        let outcome = match prepared_expansion.expansion {
            PreparedMacroExpansion::Syntax(syntax) => {
                MacroExpansionAttemptOutcome::Generated(syntax)
            }
            PreparedMacroExpansion::Failed => MacroExpansionAttemptOutcome::Complete,
            PreparedMacroExpansion::Pending(pending) => {
                MacroExpansionAttemptOutcome::PendingExpansion(pending)
            }
        };

        let mut attempt = Self::new(
            call_id,
            call,
            Some(path_text.to_string()),
            outcome,
            MacroExpansionAttemptRecord::Declarative {
                compile: prepared_expansion.compile,
                expand: prepared_expansion.expand,
            },
        );
        attempt.origin.dollar_crate = Some(resolved.definition.data.dollar_crate);
        Ok(attempt)
    }

    fn builtin(
        kind: BuiltinMacroKind,
        call_id: usize,
        call: &MacroCallSite,
        state: &CrateBuilder,
        macro_name: &str,
        macro_source_file_resolutions: &MacroSourceFileResolutions,
    ) -> Self {
        match kind {
            // Expression builtins add no items. Derives run from attributes, while unsupported
            // compiler builtins need dedicated lowering before their output can be collected.
            BuiltinMacroKind::Expr(_)
            | BuiltinMacroKind::IgnoredByDefMap
            | BuiltinMacroKind::Derive(_)
            | BuiltinMacroKind::Unsupported => Self::skipped(call_id, call),
            BuiltinMacroKind::CfgSelect => Self::cfg_select(call_id, call, state, macro_name),
            BuiltinMacroKind::Include => Self::include_file(
                call_id,
                call,
                state,
                macro_name,
                macro_source_file_resolutions,
            ),
        }
    }

    pub(crate) fn needs_expansion(&self) -> bool {
        matches!(
            self.outcome,
            MacroExpansionAttemptOutcome::PendingExpansion(_)
        )
    }

    pub(super) fn take_pending_expansion(&mut self) -> Option<PendingMacroExpansion> {
        let outcome = std::mem::replace(&mut self.outcome, MacroExpansionAttemptOutcome::Complete);
        match outcome {
            MacroExpansionAttemptOutcome::PendingExpansion(pending) => Some(pending),
            other => {
                self.outcome = other;
                None
            }
        }
    }

    pub(super) fn set_expansion_result(&mut self, syntax: Option<ExpansionSyntax>) {
        self.outcome = match syntax {
            Some(syntax) => MacroExpansionAttemptOutcome::Generated(syntax),
            None => MacroExpansionAttemptOutcome::Complete,
        };
    }
}

/// One accounting event produced while classifying and preparing a macro attempt.
///
/// Each attempt has one classification. Declarative calls also carry the runtime's compile and
/// expansion-cache records; worker results are recorded later when execution finishes.
enum MacroExpansionAttemptRecord {
    Expander,
    Skipped,
    RecursionLimitReached,
    Unresolved,
    BuiltinExpanded,
    BuiltinFailed,
    SourceRequested,
    Declarative {
        compile: MacroCompileRecord,
        expand: Option<MacroExpandRecord>,
    },
}

impl MacroExpansionAttemptRecord {
    fn record(self, macro_name: &str) {
        metric::MACRO_CALLS_SEEN.inc();

        let (compile, expand) = match self {
            Self::RecursionLimitReached => {
                metric::MACRO_RECURSION_LIMIT_REACHED.record_bool(true);
                metric::MACRO_CALLS_SKIPPED.inc();
                metric::MACRO_CALLS_SKIPPED_BY_LIMIT.inc();
                return;
            }
            Self::Expander => return,
            Self::Skipped => {
                metric::MACRO_CALLS_SKIPPED.inc();
                return;
            }
            Self::Unresolved => {
                metric::MACRO_CALLS_UNRESOLVED.inc();
                metric::UNRESOLVED_BY_NAME.inc(macro_name);
                return;
            }
            Self::BuiltinExpanded => {
                metric::MACRO_CALLS_RESOLVED.inc();
                metric::MACRO_CALLS_EXPANDED.inc();
                return;
            }
            Self::BuiltinFailed => {
                metric::MACRO_CALLS_RESOLVED.inc();
                metric::MACRO_CALLS_FAILED.inc();
                metric::MACRO_EXPAND_FAILURES.inc();
                metric::FAILED_EXPAND_BY_NAME.inc(macro_name);
                return;
            }
            Self::SourceRequested => return,
            Self::Declarative { compile, expand } => {
                metric::MACRO_CALLS_RESOLVED.inc();
                (compile, expand)
            }
        };

        match compile {
            MacroCompileRecord::CacheHit { failed } => {
                metric::MACRO_COMPILE_CACHE_HITS.inc();
                if failed {
                    metric::MACRO_CALLS_FAILED.inc();
                    metric::MACRO_COMPILE_FAILURES.inc();
                    metric::FAILED_COMPILE_BY_NAME.inc(macro_name);
                }
            }
            MacroCompileRecord::Attempt { elapsed, failed } => {
                metric::MACRO_COMPILE_ATTEMPTS.inc();
                metric::TIMING_COMPILE_MACROS.record(elapsed);
                if failed {
                    metric::MACRO_CALLS_FAILED.inc();
                    metric::MACRO_COMPILE_FAILURES.inc();
                    metric::FAILED_COMPILE_BY_NAME.inc(macro_name);
                }
            }
        }

        if let Some(expand) = expand {
            match expand {
                MacroExpandRecord::CacheHit { failed } => {
                    metric::MACRO_EXPAND_CACHE_HITS.inc();
                    if failed {
                        metric::MACRO_CALLS_FAILED.inc();
                        metric::MACRO_EXPAND_FAILURES.inc();
                        metric::FAILED_EXPAND_BY_NAME.inc(macro_name);
                    } else {
                        metric::MACRO_CALLS_EXPANDED.inc();
                    }
                }
                MacroExpandRecord::Attempt => {
                    metric::MACRO_EXPAND_ATTEMPTS.inc();
                }
            }
        }
    }
}

enum MacroExpansionAttemptOutcome {
    /// The attempt has no output to collect and needs no retry.
    Complete,
    /// Lookup may succeed after another import wave.
    WaitingForImports,
    RecursionLimitReached,
    Generated(ExpansionSyntax),
    NeedsMacroIncludeFile(MacroSourceFileRequest),
    ItemTreeFile(FileId),
    ItemTreeFragment {
        file_id: FileId,
        items: Vec<ItemTreeId>,
    },
    PendingExpansion(PendingMacroExpansion),
}
