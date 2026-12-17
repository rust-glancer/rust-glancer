//! Evaluate one item's attributes and derives without adding their output to scope.

use std::{mem, sync::Arc};

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{BodySource, CrateRef, LocalDefRef, ModuleRef, Path, ProcMacroKind};
use rg_item_tree::ItemNode;
use rg_macro_runtime::{ExpansionSyntax, MacroExpansionRuntime};
use rg_proc_macro_expander::{
    AttributeEffect, ExpanderDefinition, ExpanderInput, ExpanderOutput, ProcExpander,
};
use rg_source::QueryContext;
use rg_syntax::{AstNode as _, ast};
use rg_text::RustEdition;
use rg_tt::Span as TtSpan;
use wincode::{SchemaRead, SchemaWrite};

use super::{
    calls::{ExpanderBinding, ExpanderCalls, ResolvedCall},
    owner::OwnerSyntax,
    reads::AnnotatedItemInputs,
};
use crate::{
    DefMapQuery, DefMapSource, FunctionAttributeInputs, GeneratedItemStore, ItemSource,
    MacroDefinitionView, expander::ExpanderCall,
};

/// Decide the fate of the written item independently of any siblings queued
/// by an earlier attribute. Only replacement requires a new source file.
#[derive(Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(crate) enum OwnerDecision<T> {
    #[default]
    Keep,
    Replace(T),
    Remove,
}

/// The destination accepts the syntax before the attribute walk can stop.
/// A module accepts item contributions, a trait accepts associated items.
#[derive(Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(crate) struct ExpanderEvaluation<T = Contribution> {
    pub(crate) additions: Vec<T>,
    pub(crate) decision: OwnerDecision<T>,
    pub(super) inputs: AnnotatedItemInputs,
    /// A missing name may resolve on retry. Other macros may still contribute usable output.
    pub(crate) has_unresolved_names: bool,
}

impl<T> Default for ExpanderEvaluation<T> {
    fn default() -> Self {
        Self {
            additions: Vec::new(),
            decision: OwnerDecision::Keep,
            inputs: AnnotatedItemInputs::default(),
            has_unresolved_names: false,
        }
    }
}

impl ExpanderEvaluation {
    /// Look up names from the lowered header first. Even an attribute such as
    /// `#[rustfmt::skip]` on a large inline module should not make its contents
    /// an input of scope construction. Unresolved names can still resolve on retry.
    /// Once a rule is available, the full evaluation handles the order of calls.
    pub(crate) fn without_rule<'defs>(
        node: &ItemNode,
        db: &QueryContext<'_>,
        cfg: CfgEvaluator<'_>,
        mut resolve: impl FnMut(&Path) -> Result<Option<MacroDefinitionView<'defs>>>,
    ) -> Result<Option<Self>> {
        let mut result = Self::default();
        let mut helpers = Vec::new();
        for call in node.derive_calls() {
            if call
                .predicate
                .as_ref()
                .is_some_and(|p| !cfg.is_predicate_enabled(p))
            {
                continue;
            }
            let Some(definition) = resolve(&call.path)? else {
                result.has_unresolved_names = true;
                continue;
            };
            if definition
                .expander_definition(db)?
                .is_some_and(|rule| rule.kind == ProcMacroKind::Derive)
            {
                return Ok(None);
            }
            helpers.extend(definition.helper_attrs());
        }
        for attr in &node.macro_attributes {
            if attr
                .predicate
                .as_ref()
                .is_some_and(|p| !cfg.is_predicate_enabled(p))
                || attr
                    .path
                    .relative_single_name()
                    .is_some_and(|name| helpers.contains(&name))
            {
                continue;
            }
            let Some(definition) = resolve(&attr.path)? else {
                result.has_unresolved_names = true;
                continue;
            };
            if definition
                .expander_definition(db)?
                .is_some_and(|rule| rule.kind == ProcMacroKind::Attribute)
            {
                return Ok(None);
            }
        }
        Ok(Some(result))
    }

    /// Collect editor inputs for a function declared inside another body. Its attribute can
    /// come from a `use` inside the enclosing block, so evaluate it after collecting the block's
    /// declarations. The caller gets the inputs for the written function's body and its hover notes.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn local_function_inputs(
        function: ast::Fn,
        source: BodySource,
        module: ModuleRef,
        fallback: ModuleRef,
        edition: RustEdition,
        cfg: CfgEvaluator<'_>,
        db: &QueryContext<'_>,
        definitions: &dyn DefMapSource,
        runtime: &mut MacroExpansionRuntime,
    ) -> Result<FunctionAttributeInputs> {
        let owner =
            OwnerSyntax::written_function(function, source, module.origin.origin_crate(), edition);
        let defs = DefMapQuery::new(definitions);
        let result = Self::run(
            &owner,
            module,
            None,
            true,
            db,
            cfg,
            |path| {
                let resolver = defs.name_resolver();
                let scope = resolver.attribute_scope(module, fallback, path)?;
                Ok(resolver.attribute_definition(scope, path)?.map(Into::into))
            },
            |id, rule| runtime.expander(id, rule),
            Some,
        )?;
        let mut expressions = Vec::new();
        if matches!(result.decision, OwnerDecision::Keep) {
            for expr in result.inputs.expressions {
                expressions.extend(expr.syntax(db)?);
            }
        }
        let mut notes = Vec::new();
        for note in result.inputs.written.notes {
            notes.extend(note.resolve(db)?);
        }
        Ok(FunctionAttributeInputs { expressions, notes })
    }
}

impl<T> ExpanderEvaluation<T> {
    /// Try attributes in written order. A forwarding rule keeps the item available for the
    /// next attribute. The first replacement that passes syntax checks ends the walk. If the
    /// item survives, each derive runs on the same capture of the item that remains.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run(
        owner: &OwnerSyntax<'_>,
        module: ModuleRef,
        dollar_crate: Option<CrateRef>,
        include_attributes: bool,
        db: &QueryContext<'_>,
        cfg: CfgEvaluator<'_>,
        mut resolve: impl FnMut(&Path) -> Result<Option<ExpanderBinding>>,
        mut compile: impl FnMut(LocalDefRef, &Arc<ExpanderDefinition>) -> Option<Arc<ProcExpander>>,
        accept: impl Fn(Contribution) -> Option<T>,
    ) -> Result<Self> {
        let ExpanderCalls {
            attributes,
            derives,
            mut excluded_from_capture,
            has_unresolved_derives,
        } = ExpanderCalls::discover(
            owner,
            dollar_crate,
            include_attributes,
            db,
            cfg,
            &mut resolve,
        )?;
        let mut result = Self {
            has_unresolved_names: has_unresolved_derives,
            ..Self::default()
        };

        for attribute in attributes {
            // A missing name can resolve after imports change. A known macro without a
            // registry rule has no output for this pass.
            let Some(definition) = resolve(&attribute.path)? else {
                result.has_unresolved_names = true;
                continue;
            };
            let range = attribute.meta.syntax().text_range();
            let site = owner.invocation_site(range);
            let Some(call) = definition.into_call(db, ProcMacroKind::Attribute, site)? else {
                continue;
            };
            // Given `#[first] #[second] fn f() {}`, the first rule sees `#[second]`.
            // If the item survives, the second rule receives the function with both removed.
            excluded_from_capture.insert(range);
            let invocation = ExpanderCall::items(&call.rule, call.site);
            let owner_tokens = match owner.capture(cfg, &excluded_from_capture) {
                Ok(tokens) => tokens,
                Err(reason) => {
                    invocation.failure(reason);
                    continue;
                }
            };
            let Some(arguments) = owner.attribute_arguments(&attribute.meta, call.site) else {
                continue;
            };
            let input = ExpanderInput::Attribute {
                arguments: &arguments,
                owner: &owner_tokens,
            };
            let compiled = compile(call.def_ref, &call.rule);
            if let Some(expansion) = invocation.expand_items(compiled, input, cfg) {
                result.accept(owner, expansion, &call, module, &accept);
                if !matches!(result.decision, OwnerDecision::Keep) {
                    return Ok(result);
                }
            }
        }

        // The item survived its attributes. Every derive sees the same remaining item.
        if !derives.is_empty() {
            let captured = owner.capture(cfg, &excluded_from_capture);
            for call in derives {
                let invocation = ExpanderCall::items(&call.rule, call.site);
                let owner_tokens = match &captured {
                    Ok(tokens) => tokens,
                    Err(reason) => {
                        invocation.failure(*reason);
                        continue;
                    }
                };
                let input = ExpanderInput::Derive(owner_tokens);
                let compiled = compile(call.def_ref, &call.rule);
                let Some(mut expansion) = invocation.expand_items(compiled, input, cfg) else {
                    continue;
                };
                // Keep the bundle's input help when a built-in supplies the Rust.
                if let Some(builtin) = call.input.builtin(db)?
                    && let Some(output) = invocation.builtin_derive(
                        db,
                        builtin,
                        module.origin.origin_crate(),
                        owner_tokens,
                    )?
                {
                    expansion.output = Some(output);
                }
                result.accept(owner, expansion, &call, module, &accept);
            }
        }
        Ok(result)
    }

    /// Keep the inputs even when the generated declarations could not be used.
    fn accept(
        &mut self,
        owner: &OwnerSyntax<'_>,
        expansion: ExpanderOutput<Option<ExpansionSyntax>>,
        call: &ResolvedCall,
        module: ModuleRef,
        accept: &impl Fn(Contribution) -> Option<T>,
    ) {
        if expansion.attribute == Some(AttributeEffect::Remove) {
            self.decision = OwnerDecision::Remove;
        } else if let Some(syntax) = expansion.output {
            let replaces = expansion.attribute == Some(AttributeEffect::Replace);
            let contribution = Contribution {
                syntax,
                name: call.rule.export.to_string(),
                defining_crate: call.dollar_crate,
                site: call.site,
                macro_input_span: replaces.then(|| owner.macro_input_span(call.site)),
            };
            if let Some(output) = accept(contribution) {
                if replaces {
                    self.decision = OwnerDecision::Replace(output);
                } else {
                    self.additions.push(output);
                }
            }
        }
        self.inputs.record_expansion(
            owner,
            module,
            call,
            matches!(self.decision, OwnerDecision::Keep),
            expansion.notes,
            expansion.reads,
        );
    }

    /// Keep reads and hover notes on their written tokens even if an attribute replaces the item.
    /// An expression such as `request.user` from `#[instrument(fields(user = request.user))]`
    /// needs the original function's parameters. Save it for body lowering only if that function
    /// survives all its attributes.
    pub(crate) fn record_inputs(
        &mut self,
        source: ItemSource,
        store: &mut GeneratedItemStore,
        keep_written_item: bool,
    ) {
        if keep_written_item {
            store
                .expander_expressions
                .extend(self.inputs.expressions.drain(..).map(|expr| (source, expr)));
        }
        mem::take(&mut self.inputs.written).record_into(&mut store.expander_inputs);
    }
}

#[derive(Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(crate) struct Contribution<S = ExpansionSyntax> {
    pub(crate) syntax: S,
    pub(crate) name: String,
    pub(crate) defining_crate: CrateRef,
    pub(crate) site: TtSpan,
    pub(crate) macro_input_span: Option<TtSpan>,
}
