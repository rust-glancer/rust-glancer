//! Expand a macro after name resolution has identified its definition.
//!
//! Callers decide which macro definition is visible at a call site. For a Rust
//! declarative macro the runtime compiles the definition, reuses a previous result or
//! runs the pending expansion. For a registry rule it keeps the compiled expander.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::Context as _;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, LocalDefRef};
use rg_macro_expand::ExpansionOrigin;
use rg_proc_macro_expander::{ExpanderDefinition, ExpanderInput, ExpanderOutput, ProcExpander};
use rg_tt::TopSubtree;

use super::{
    ExpansionParseKind, ExpansionSyntax,
    cache::{
        CachedPreparedMacroExpansion, MacroCompileRecord, MacroExpandRecord, MacroExpansionCache,
    },
    executor::{
        MacroExpansionExecutor, MacroExpansionJob, MacroExpansionOutput, MacroExpansionWork,
    },
};

/// Keeps compiled definitions available across calls. Declarative macros can also
/// reuse a previous expansion or run a batch of pending calls on the worker pool.
pub struct MacroExpansionRuntime {
    cache: MacroExpansionCache,
    executor: Option<MacroExpansionExecutor>,
    expanders: HashMap<LocalDefRef, CompiledExpander>,
}

struct CompiledExpander {
    definition: Arc<ExpanderDefinition>,
    expander: Option<Arc<ProcExpander>>,
}

impl MacroExpansionRuntime {
    pub fn new() -> Self {
        Self {
            cache: MacroExpansionCache::default(),
            executor: None,
            expanders: HashMap::new(),
        }
    }

    /// Callers reading the same tracked rule share its allocation. A refreshed rule gets a
    /// new allocation, even when the macro still resolves to the same Rust definition.
    pub fn expander(
        &mut self,
        export: LocalDefRef,
        definition: &Arc<ExpanderDefinition>,
    ) -> Option<Arc<ProcExpander>> {
        if let Some(saved) = self.expanders.get(&export)
            && Arc::ptr_eq(&saved.definition, definition)
        {
            return saved.expander.clone();
        }
        let origin = export.origin.origin_crate();
        let package_id = u32::try_from(origin.package.0).ok()?;
        let crate_id = u32::try_from(origin.crate_id.0).ok()?;
        let expander = match ProcExpander::compile(definition) {
            Ok(mut expander) => {
                // Even through a re-export, `$crate` names the crate that declared the macro.
                expander.bind_dollar_crate(package_id, crate_id);
                Some(Arc::new(expander))
            }
            Err(error) => {
                tracing::warn!(expander = %definition.export, %error, "could not compile proc-macro expander");
                None
            }
        };
        self.expanders.insert(
            export,
            CompiledExpander {
                definition: Arc::clone(definition),
                expander: expander.clone(),
            },
        );
        expander
    }

    pub fn expand_proc_macro(
        &mut self,
        export: LocalDefRef,
        definition: &Arc<ExpanderDefinition>,
        input: ExpanderInput<'_>,
        site: rg_tt::Span,
        cfg: Option<CfgEvaluator<'_>>,
    ) -> Option<ExpanderOutput> {
        self.expander(export, definition)?.expand(input, site, cfg)
            .inspect_err(|error| tracing::debug!(expander = %definition.export, %error, "proc-macro expander could not expand input"))
            .ok().flatten()
    }

    /// Prepare one resolved macro call for use by a policy layer such as def-map finalization.
    pub fn prepare_expansion(
        &mut self,
        request: MacroExpansionRequest<'_>,
    ) -> PreparedMacroExpansionResult {
        let compile_result = self.cache.compile(request.def_ref, request.definition);
        let Some(macro_) = compile_result.macro_ else {
            return PreparedMacroExpansionResult {
                expansion: PreparedMacroExpansion::Failed,
                compile: compile_result.record,
                expand: None,
            };
        };

        let prepared_expansion = self.cache.prepare_expansion(request, macro_);

        let expansion = match prepared_expansion.expansion {
            CachedPreparedMacroExpansion::Syntax(syntax) => PreparedMacroExpansion::Syntax(syntax),
            CachedPreparedMacroExpansion::Failed => PreparedMacroExpansion::Failed,
            CachedPreparedMacroExpansion::Work(work) => {
                PreparedMacroExpansion::Pending(PendingMacroExpansion { work })
            }
        };

        PreparedMacroExpansionResult {
            expansion,
            compile: compile_result.record,
            expand: Some(prepared_expansion.record),
        }
    }

    /// Expand one resolved call immediately and cache the result.
    pub fn expand_now(&mut self, request: MacroExpansionRequest<'_>) -> Option<ExpansionSyntax> {
        match self.prepare_expansion(request).expansion {
            PreparedMacroExpansion::Syntax(syntax) => Some(syntax),
            PreparedMacroExpansion::Failed => None,
            PreparedMacroExpansion::Pending(pending) => {
                let syntax = pending.work.expand_syntax();
                let generated_syntax = syntax.generated_syntax;
                self.cache
                    .insert_expansion(syntax.key, generated_syntax.clone());
                generated_syntax
            }
        }
    }

    /// Execute pending expansion work and update the runtime cache before returning results.
    pub fn expand_pending_batch(
        &mut self,
        jobs: Vec<(usize, PendingMacroExpansion)>,
    ) -> anyhow::Result<Vec<CompletedMacroExpansion>> {
        if jobs.is_empty() {
            return Ok(Vec::new());
        }

        let jobs = jobs
            .into_iter()
            .map(|(id, pending)| MacroExpansionJob {
                id,
                work: *pending.work,
            })
            .collect::<Vec<_>>();

        // Crate-local collectors often expose just one call at a time, especially along a chain
        // of generated macros. A single job has no parallel work; avoid a worker-pool round trip.
        let outputs = if jobs.len() == 1 {
            vec![jobs.into_iter().next().expect("one expansion job").expand()]
        } else {
            self.executor()?.expand_jobs(jobs)
        };
        let outputs = outputs
            .into_iter()
            .map(|output| self.record_output(output))
            .collect::<Vec<_>>();

        Ok(outputs)
    }

    fn executor(&mut self) -> anyhow::Result<&MacroExpansionExecutor> {
        if self.executor.is_none() {
            self.executor = Some(
                MacroExpansionExecutor::new()
                    .context("while attempting to initialize macro expansion runtime")?,
            );
        }

        Ok(self
            .executor
            .as_ref()
            .expect("macro expansion executor should be initialized"))
    }

    fn record_output(&mut self, output: MacroExpansionOutput) -> CompletedMacroExpansion {
        let generated_syntax = output.generated_syntax;
        self.cache
            .insert_expansion(output.key, generated_syntax.clone());

        CompletedMacroExpansion {
            id: output.id,
            macro_name: output.macro_name,
            elapsed: output.elapsed,
            generated_syntax,
        }
    }
}

impl Default for MacroExpansionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

/// Operation-local sharing for independent owners expanding macros in parallel.
///
/// Resolution still happens in each caller's query frame. Only compilation and expansion results
/// are shared; the expensive matcher runs outside the cache lock.
/// Callers must keep the runtime within one source revision: compiled definitions are keyed by
/// their IDs, and the same ID can have a different macro body after an edit. The runtime itself
/// has no query context or source reads with which to detect that change.
pub struct SharedMacroExpansionRuntime(Mutex<MacroExpansionRuntime>);

impl SharedMacroExpansionRuntime {
    pub fn new() -> Self {
        Self(Mutex::new(MacroExpansionRuntime::new()))
    }

    pub fn expand_proc_macro(
        &self,
        export: LocalDefRef,
        definition: &Arc<ExpanderDefinition>,
        input: ExpanderInput<'_>,
        site: rg_tt::Span,
        cfg: Option<CfgEvaluator<'_>>,
    ) -> Option<ExpanderOutput> {
        let expander = self
            .0
            .lock()
            .expect("macro cache lock poisoned")
            .expander(export, definition)?;
        expander.expand(input, site, cfg).ok().flatten()
    }

    /// Reuse cached work or expand on the calling thread. Parallelism comes from the callers;
    /// this path does not start another worker pool.
    pub fn expand(&self, request: MacroExpansionRequest<'_>) -> Option<ExpansionSyntax> {
        let prepared = self
            .0
            .lock()
            .expect("macro cache lock poisoned")
            .prepare_expansion(request);
        match prepared.expansion {
            PreparedMacroExpansion::Syntax(syntax) => Some(syntax),
            PreparedMacroExpansion::Failed => None,
            PreparedMacroExpansion::Pending(pending) => {
                // Release the cache lock while matching. Two callers can compute the same miss,
                // but publishing either result is safe: both used the same expansion inputs.
                let expanded = pending.work.expand_syntax();
                self.0
                    .lock()
                    .expect("macro cache lock poisoned")
                    .cache
                    .insert_expansion(expanded.key, expanded.generated_syntax.clone());
                expanded.generated_syntax
            }
        }
    }
}

impl Default for SharedMacroExpansionRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for SharedMacroExpansionRuntime {
    fn eq(&self, other: &Self) -> bool {
        // A transient service has identity, not a semantic answer to compare across revisions.
        std::ptr::eq(self, other)
    }
}

/// Borrowed declarative-macro syntax needed by the expansion runtime.
///
/// The runtime needs the token trees and the crate for template `$crate`. The tokens already
/// carry the editions used by the macro compiler.
#[derive(Clone, Copy)]
pub enum DeclarativeMacroDefinition<'a> {
    MacroRules {
        dollar_crate: CrateRef,
        body: Option<&'a TopSubtree>,
    },
    MacroDef {
        dollar_crate: CrateRef,
        args: Option<&'a TopSubtree>,
        body: Option<&'a TopSubtree>,
    },
}

impl DeclarativeMacroDefinition<'_> {
    pub(crate) fn dollar_crate(self) -> CrateRef {
        match self {
            Self::MacroRules { dollar_crate, .. } | Self::MacroDef { dollar_crate, .. } => {
                dollar_crate
            }
        }
    }
}

/// A macro call after the caller has resolved the callee definition.
pub struct MacroExpansionRequest<'a> {
    /// Nested calls inherit the expander's matcher, transcriber and output limits.
    pub expansion_origin: ExpansionOrigin,
    pub def_ref: LocalDefRef,
    pub definition: DeclarativeMacroDefinition<'a>,
    pub path_text: &'a str,
    pub args: &'a TopSubtree,
    pub call_site: rg_tt::Span,
    pub parse_kind: ExpansionParseKind,
}

/// Prepared expansion payload together with compile/expand accounting events.
pub struct PreparedMacroExpansionResult {
    pub expansion: PreparedMacroExpansion,
    pub compile: MacroCompileRecord,
    pub expand: Option<MacroExpandRecord>,
}

/// Either already-expanded syntax, a known failed expansion, or pending runtime-owned work.
pub enum PreparedMacroExpansion {
    Syntax(ExpansionSyntax),
    Failed,
    Pending(PendingMacroExpansion),
}

/// Runtime-owned expansion work that callers may queue and execute later.
pub struct PendingMacroExpansion {
    // Pending work owns token trees and its replay key. Keep that payload out of the small
    // cache-hit/failed variants that are passed through every expansion attempt.
    work: Box<MacroExpansionWork>,
}

/// Completed expansion work after runtime cache insertion.
pub struct CompletedMacroExpansion {
    pub id: usize,
    pub macro_name: String,
    pub elapsed: Duration,
    pub generated_syntax: Option<ExpansionSyntax>,
}
