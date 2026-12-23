//! Interpret one invocation of a known proc-macro rule. All callers use the
//! same counters, whether they run in module collection, an impl or a body.
//! Nothing here is kept in the resulting project.

use std::{path::PathBuf, sync::Arc};

use rg_builtin_proc_macros::{BuiltinError, BuiltinProcMacro};
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{BodySource, CrateRef, ModuleRef};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax};
use rg_proc_macro_expander::{
    AttributeEffect, ExpanderContext, ExpanderDefinition, ExpanderDependencies, ExpanderFailure,
    ExpanderInput, ExpanderOutput, ExpanderResult, ProcExpander, builtin,
};
use rg_source::QueryContext;
use rg_tt::{Span, TopSubtree};
use rg_workspace::{PackageInput, WorkspaceInput};

use crate::{CrateDependencies, MacroDefinitionView, profile::metric};

/// Use the same roots as Rust path resolution. For example, a build script
/// and the library in its package can see different names. Share the lookup
/// during this operation and drop it when the operation finishes.
#[ajika::query(transient, returns(ref))]
fn expander_dependencies(
    db: &QueryContext<'_>,
    caller: CrateRef,
) -> ajika::Result<ExpanderDependencies> {
    let roots = CrateDependencies::at(caller).roots(db)?;
    let mut dependencies = ExpanderDependencies::default();
    for (name, module) in roots.iter() {
        let package = PackageInput::at(module.origin.origin_crate().package).name(db)?;
        dependencies.insert(name.clone(), package.into());
    }
    Ok(dependencies)
}

pub(crate) struct ExpanderCall<'a> {
    db: &'a QueryContext<'a>,
    pub(crate) module: ModuleRef,
    rule: &'a ExpanderDefinition,
    pub(crate) site: Span,
    position: ExpansionParseKind,
    // Body token IDs are relative to one invocation. Keep its file offset for diagnostics.
    source: Option<BodySource>,
}

impl<'a> ExpanderCall<'a> {
    pub(crate) fn items(
        db: &'a QueryContext<'a>,
        module: ModuleRef,
        rule: &'a ExpanderDefinition,
        site: Span,
    ) -> Self {
        Self {
            db,
            module,
            rule,
            site,
            position: ExpansionParseKind::Items,
            source: None,
        }
    }

    pub(crate) fn body(
        db: &'a QueryContext<'a>,
        module: ModuleRef,
        rule: &'a ExpanderDefinition,
        site: Span,
        position: ExpansionParseKind,
        source: BodySource,
    ) -> Self {
        Self {
            db,
            module,
            rule,
            site,
            position,
            source: Some(source),
        }
    }

    /// A forwarding attribute leaves the written declaration in place.
    /// All other item results must parse before they can enter collection.
    pub(crate) fn expand_items(
        &self,
        compiled: Option<Arc<ProcExpander>>,
        input: ExpanderInput<'_>,
        cfg: CfgEvaluator<'_>,
    ) -> ajika::Result<Option<ExpanderOutput<Option<ExpansionSyntax>>>> {
        let Some(expansion) = self.invoke(compiled, Some(cfg), |expander, context| {
            expander.expand(input, self.site, context)
        })?
        else {
            return Ok(None);
        };
        // Removal has no generated source to parse. Its reads still belong
        // to the written invocation.
        if expansion.attribute == Some(AttributeEffect::Remove) {
            return Ok(Some(expansion.map_output(|_| None)));
        }
        if expansion.forwards_owner() {
            metric::EXPANDER_FORWARDED.inc();
            if matches!(&expansion.output, ExpanderResult::Rust(tokens) if tokens.iter().is_empty())
            {
                return Ok(Some(expansion.map_output(|_| None)));
            }
        }
        Ok(Some(expansion.parse(ExpansionParseKind::Items).map_output(
            |output| match self.output(output) {
                Some(ExpanderResult::Rust(syntax)) => Some(syntax),
                Some(ExpanderResult::Unknown | ExpanderResult::Opaque(_)) | None => None,
            },
        )))
    }

    /// Only a genuine miss is quiet. After a match we still need to parse
    /// the output in the caller's position before counting it as usable.
    pub(crate) fn invoke<T>(
        &self,
        compiled: Option<Arc<ProcExpander>>,
        cfg: Option<CfgEvaluator<'_>>,
        expand: impl FnOnce(&ProcExpander, ExpanderContext<'_>) -> anyhow::Result<Option<T>>,
    ) -> ajika::Result<Option<T>> {
        let Some(compiled) = compiled else {
            metric::EXPANDER_COMPILE_FAILED.inc();
            self.debug("could not compile rule");
            return Ok(None);
        };
        // A failed input read must propagate through Ajika. Only errors
        // from interpreting the rule count as failed expansions.
        let dependencies = if compiled.needs_dependencies() {
            Some(expander_dependencies(
                self.db,
                self.module.origin.origin_crate(),
            )?)
        } else {
            None
        };
        let context = ExpanderContext { cfg, dependencies };
        Ok(match expand(&compiled, context) {
            Ok(Some(value)) => Some(value),
            Ok(None) => {
                metric::EXPANDER_NO_MATCH.inc();
                None
            }
            Err(error) => {
                self.failure(ExpanderFailure::evaluation(&error));
                None
            }
        })
    }

    /// A match can still provide input reads and notes if its output is
    /// invalid. Only consume the result here, leaving those inputs intact.
    pub(crate) fn output(
        &self,
        output: Result<ExpanderResult<ExpansionSyntax>, ExpanderFailure>,
    ) -> Option<ExpanderResult<ExpansionSyntax>> {
        match &output {
            Ok(ExpanderResult::Rust(_)) => metric::EXPANDER_EXPANDED.inc(),
            Ok(ExpanderResult::Opaque(_)) => metric::EXPANDER_OPAQUE.inc(),
            Ok(ExpanderResult::Unknown) => metric::EXPANDER_UNKNOWN.inc(),
            Err(reason) => self.failure(*reason),
        }
        output.ok()
    }

    pub(crate) fn failure(&self, reason: ExpanderFailure) {
        match reason {
            ExpanderFailure::Limit(_) => metric::EXPANDER_LIMIT_REACHED.inc(),
            ExpanderFailure::Capture | ExpanderFailure::Evaluation | ExpanderFailure::Reads => {
                metric::EXPANDER_EVALUATION_FAILED.inc()
            }
            ExpanderFailure::Syntax
            | ExpanderFailure::Unsupported
            | ExpanderFailure::OpaquePosition => metric::EXPANDER_INVALID_OUTPUT.inc(),
        }
        self.debug(reason);
    }

    /// Look up project data through the caller's query. A Pest grammar
    /// belongs to the package containing the derive, even through a re-export.
    pub(crate) fn builtin_derive(
        &self,
        builtin: BuiltinProcMacro,
        owner: &TopSubtree,
    ) -> anyhow::Result<Option<ExpansionSyntax>> {
        let Some(root) = PackageInput::at(self.module.origin.origin_crate().package)
            .root_dir(self.db)?
            .into_os_string()
        else {
            return self.builtin(Err(BuiltinError::MissingInput));
        };
        let result =
            builtin::expand_derive(builtin, owner, self.site, &PathBuf::from(root), |path| {
                MacroDefinitionView::read_builtin_file(self.db, path)
            });
        self.builtin(result)
    }

    /// SQLx also looks for metadata at the workspace root.
    pub(crate) fn builtin_body(
        &self,
        builtin: BuiltinProcMacro,
        args: &TopSubtree,
    ) -> anyhow::Result<Option<ExpansionSyntax>> {
        let package =
            PackageInput::at(self.module.origin.origin_crate().package).root_dir(self.db)?;
        let workspace = WorkspaceInput::at(()).root_dir(self.db)?;
        let (Some(package), Some(workspace)) =
            (package.into_os_string(), workspace.into_os_string())
        else {
            return self.builtin(Err(BuiltinError::MissingInput));
        };
        let result = builtin::expand_body(
            builtin,
            args,
            self.site,
            self.position,
            &PathBuf::from(package),
            &PathBuf::from(workspace),
            |path| MacroDefinitionView::read_builtin_file(self.db, path),
        );
        self.builtin(result)
    }

    /// Built-ins supplement a matched registry rule. Missing data leaves the
    /// rule in charge. A failed query still has to reach the query engine.
    fn builtin(
        &self,
        result: Result<ExpansionSyntax, BuiltinError>,
    ) -> anyhow::Result<Option<ExpansionSyntax>> {
        match result {
            Ok(value) => {
                metric::EXPANDER_BUILTIN_EXPANDED.inc();
                return Ok(Some(value));
            }
            Err(BuiltinError::Read(error)) => return Err(error),
            Err(BuiltinError::Unsupported) => metric::EXPANDER_BUILTIN_UNSUPPORTED.inc(),
            Err(BuiltinError::MissingInput) => {
                metric::EXPANDER_BUILTIN_MISSING.inc();
                self.debug("missing optional built-in input");
            }
            Err(BuiltinError::LimitReached) => {
                metric::EXPANDER_REJECTED_LIMIT.inc();
                self.debug("built-in expansion limit reached");
            }
        }
        Ok(None)
    }

    /// Parsing can succeed without producing the node body lowering needs.
    pub(crate) fn body_node<N>(&self, node: Option<N>) -> Option<N> {
        if node.is_none() {
            metric::EXPANDER_REJECTED_BODY.inc();
            self.debug("unexpected syntax in body");
        }
        node
    }

    fn debug(&self, reason: impl std::fmt::Display) {
        tracing::debug!(
            export = %self.rule.export,
            kind = ?self.rule.kind,
            position = ?self.position,
            site = ?self.site,
            source = ?self.source,
            %reason,
            "proc-macro expansion"
        );
    }
}
