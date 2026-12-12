//! Evaluate one item's attributes and derives without adding their output to scope.

use std::{mem, sync::Arc};

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{BodySource, CrateRef, LocalDefRef, ModuleRef, Path, ProcMacroKind};
use rg_item_tree::ItemNode;
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax, MacroExpansionRuntime};
use rg_proc_macro_expander::{ExpanderDefinition, ExpanderInput, ExpanderOutput, ExpanderResult};
use rg_source::QueryContext;
use rg_syntax::{AstNode as _, ast};
use rg_text::RustEdition;
use rg_tt::Span as TtSpan;

use super::{
    calls::{ExpanderCalls, ResolvedCall},
    owner::OwnerSyntax,
    reads::AnnotatedItemInputs,
};
use crate::{
    DefMapQuery, DefMapSource, FunctionAttributeInputs, GeneratedItemStore, ItemSource,
    MacroDefinitionView,
};

/// Usable output from one pass. The caller decides whether to apply it or retry name lookup.
#[derive(Default)]
pub(crate) struct ExpanderEvaluation {
    pub(crate) additions: Vec<Contribution>,
    pub(crate) replacement: Option<Contribution>,
    inputs: AnnotatedItemInputs,
    rename_protected_span: Option<TtSpan>,
    /// A missing name may resolve on retry. Other macros may still contribute usable output.
    pub(crate) has_unresolved_names: bool,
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

    /// Try attributes in written order. A forwarding rule keeps the item available for the
    /// next attribute. The first replacement that passes syntax checks ends the walk. If the
    /// item survives, each derive runs on the same capture of the item that remains.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run<'defs>(
        owner: &OwnerSyntax,
        module: ModuleRef,
        dollar_crate: Option<CrateRef>,
        include_attributes: bool,
        db: &QueryContext<'_>,
        cfg: CfgEvaluator<'_>,
        mut resolve: impl FnMut(&Path) -> Result<Option<MacroDefinitionView<'defs>>>,
        mut expand: impl FnMut(
            LocalDefRef,
            &Arc<ExpanderDefinition>,
            ExpanderInput<'_>,
            TtSpan,
        ) -> Option<ExpanderOutput>,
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
            let Some(rule) = definition
                .expander_definition(db)?
                .filter(|rule| rule.kind == ProcMacroKind::Attribute)
            else {
                continue;
            };
            // The real macro can use input spellings that the rule omits. On a function,
            // protect the signature for rename while leaving body locals editable.
            result.rename_protected_span = Some(owner.signature_site());

            let range = attribute.meta.syntax().text_range();
            let call = ResolvedCall {
                definition,
                rule,
                site: owner.invocation_site(range),
            };
            // Given `#[first] #[second] fn f() {}`, the first rule sees `#[second]`.
            // If the item survives, the second rule receives the function with both removed.
            excluded_from_capture.insert(range);
            let Some(owner_tokens) = owner.capture(cfg, &excluded_from_capture) else {
                continue;
            };
            let Some(arguments) = owner.attribute_arguments(&attribute.meta, call.site) else {
                continue;
            };
            let input = ExpanderInput::Attribute {
                arguments: &arguments,
                owner: &owner_tokens,
            };
            if let Some(expansion) = expand(call.definition.def_ref, &call.rule, input, call.site) {
                result.accept(owner, expansion, &call, module);
                if result.replacement.is_some() {
                    return Ok(result);
                }
            }
        }

        // The item survived its attributes. Every derive sees the same remaining item.
        if !derives.is_empty()
            && let Some(owner_tokens) = owner.capture(cfg, &excluded_from_capture)
        {
            for call in derives {
                let input = ExpanderInput::Derive(&owner_tokens);
                let Some(mut expansion) =
                    expand(call.definition.def_ref, &call.rule, input, call.site)
                else {
                    continue;
                };
                // Keep the bundle's input help when a built-in supplies the Rust.
                if let Some(output) = call.expand_builtin_derive(db, module, &owner_tokens)? {
                    expansion.output = ExpanderResult::Rust(output);
                }
                result.accept(owner, expansion, &call, module);
            }
        }
        Ok(result)
    }

    /// A forwarding rule keeps the written item and can still supply reads and notes.
    /// For a rule that generates items, check the output before keeping either the declarations
    /// or their input locations. For example, `mod child;` needs a file the rule cannot supply.
    fn accept(
        &mut self,
        owner: &OwnerSyntax,
        expansion: ExpanderOutput,
        call: &ResolvedCall<'_>,
        module: ModuleRef,
    ) {
        let forwards_owner = expansion.forwards_owner;
        let (notes, roles) = if forwards_owner {
            (expansion.notes, expansion.reads)
        } else {
            let expansion = expansion.parse(ExpansionParseKind::Items);
            let Some(ExpanderResult::Rust(syntax)) = expansion.output else {
                return;
            };
            // A rule can copy a field into a getter while omitting other uses of the field.
            // Protect the full item when the rule emits generated declarations.
            self.rename_protected_span =
                Some(owner.invocation_site(owner.item.syntax().text_range()));
            let replaces_item = call.rule.kind == ProcMacroKind::Attribute;
            let contribution = Contribution {
                syntax,
                name: call.rule.export.to_string(),
                defining_crate: call.definition.data.dollar_crate,
                site: call.site,
                macro_input_span: replaces_item.then(|| owner.macro_input_span()),
            };
            if replaces_item {
                self.replacement = Some(contribution);
            } else {
                self.additions.push(contribution);
            }
            (expansion.notes, expansion.reads)
        };

        self.inputs
            .record_expansion(owner, module, call, forwards_owner, notes, roles)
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
        if let Some(site) = self.rename_protected_span {
            store.record_unverified_call(site);
            store
                .expander_inputs
                .record_rename_protection(source.file_id, site);
        }
        mem::take(&mut self.inputs.written).record_into(&mut store.expander_inputs);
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
                Ok(resolver.attribute_definition(scope, path)?)
            },
            |id, expander, input, site| {
                runtime.expand_proc_macro(id, expander, input, site, Some(cfg))
            },
        )?;
        let mut expressions = Vec::new();
        if result.replacement.is_none() {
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

pub(crate) struct Contribution {
    pub(crate) syntax: ExpansionSyntax,
    pub(super) name: String,
    pub(crate) defining_crate: CrateRef,
    pub(crate) site: TtSpan,
    pub(crate) macro_input_span: Option<TtSpan>,
}
