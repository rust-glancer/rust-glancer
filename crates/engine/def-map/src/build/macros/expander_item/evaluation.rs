//! Collect the syntax and source locations produced by all attributes and derives on one item.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{
    BodySource, CrateRef, DefMapRef, LocalDefRef, ModuleRef, Path, ProcMacroKind, Span,
};
use rg_item_tree::{DeriveMacroCall, ItemLowering};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax, MacroExpansionRuntime};
use rg_proc_macro_expander::{ExpanderDefinition, ExpanderInput, ExpanderOutput, ReadRoleKind};
use rg_source::QueryContext;
use rg_syntax::{
    AstNode as _, TextRange,
    ast::{self, HasAttrs as _},
};
use rg_text::RustEdition;
use rg_tt::Span as TtSpan;

use super::{attribute_definition, owner::OwnerSyntax, reads::InputReadResolver};
use crate::{
    AttributeExpression, DefMapQuery, DefMapSource, ExpanderInputNote, ExpanderRead,
    ExpanderReadTarget, GeneratedItemStore, ItemSource, MacroDefinitionView,
    source::expander_read::ExpanderBodyExpression,
};

#[derive(Default)]
pub(crate) struct ExpanderEvaluation {
    pub(crate) additions: Vec<Contribution>,
    pub(crate) replacement: Option<Contribution>,
    reads: Vec<ExpanderRead>,
    notes: Vec<ExpanderInputNote>,
    expressions: Vec<ExpanderBodyExpression>,
    unverified_owner: Option<TtSpan>,
    /// A missing name may resolve on retry. Other macros may still contribute usable output.
    pub(crate) has_unresolved_names: bool,
}

impl ExpanderEvaluation {
    /// Run the active macro attributes in written order before expanding the derives.
    /// A forwarding attribute leaves the same item for the next rule. A replacement
    /// ends this walk and returns the declarations produced by its rule.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn run<'defs>(
        owner: &OwnerSyntax,
        module: ModuleRef,
        dollar_crate: Option<CrateRef>,
        has_attributes: bool,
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
        let mut result = Self::default();
        let mut attributes = Vec::new();
        let mut derives = Vec::new();
        let mut helpers = BTreeMap::new();
        let mut effective = Vec::new();
        for attr in owner.item.attrs().filter(|a| a.kind().is_outer()) {
            if let Some(meta) = attr.meta() {
                CfgEvaluator::collect_active_metas(Some(cfg), meta, &mut effective);
            }
        }
        // A helper belongs to the container only after the derive that introduces it.
        // Field and variant attributes live inside the declaration and stay visible.
        for meta in &effective {
            if let Some((name, args)) = meta.as_simple_call()
                && name == "derive"
            {
                for (path, range) in DeriveMacroCall::parse_paths(args, dollar_crate) {
                    let Some(definition) = resolve(&path)? else {
                        result.has_unresolved_names = true;
                        continue;
                    };
                    for helper in definition.helpers() {
                        helpers.entry(helper.as_str()).or_insert(range.start());
                    }
                    if let Some(expander) = definition
                        .expander_definition(db)?
                        .filter(|m| m.kind == ProcMacroKind::Derive)
                    {
                        derives.push((definition, expander, owner.invocation_site(range)));
                    }
                }
            } else if has_attributes && ItemLowering::may_be_macro_attribute(meta.clone()) {
                attributes.push(meta);
            }
        }
        let mut consumed = HashSet::new();
        for meta in &effective {
            if let Some(name) = meta.simple_name()
                && helpers
                    .get(name.as_str())
                    .is_some_and(|intro| meta.syntax().text_range().start() < *intro)
            {
                consumed.insert(meta.syntax().text_range());
            }
        }
        for meta in attributes {
            if meta
                .simple_name()
                .is_some_and(|name| helpers.contains_key(name.as_str()))
            {
                continue;
            }
            let Some(path) = meta.path().and_then(|path| {
                Path::from_text(
                    &rg_syntax::utils::normalized_syntax_text(&path),
                    dollar_crate,
                )
            }) else {
                continue;
            };
            let Some(definition) = resolve(&path)? else {
                result.has_unresolved_names = true;
                continue;
            };
            let Some(expander) = definition
                .expander_definition(db)?
                .filter(|m| m.kind == ProcMacroKind::Attribute)
            else {
                continue;
            };
            // A forwarding rule may have skipped an argument such as skip(request).
            // Protect the signature, while names declared inside the written body stay editable.
            let owner_range = owner.item.syntax().text_range();
            let end = match &owner.item {
                ast::Item::Fn(f) => f.body().map(|body| body.syntax().text_range().start()),
                _ => None,
            };
            result.unverified_owner = Some(owner.invocation_site(TextRange::new(
                owner_range.start(),
                end.unwrap_or(owner_range.end()),
            )));
            let site = owner.invocation_site(meta.syntax().text_range());
            consumed.insert(meta.syntax().text_range());
            let Some(owner_tokens) = owner.capture(cfg, &consumed) else {
                continue;
            };
            let Some(arguments) = owner.attribute_arguments(meta, site) else {
                continue;
            };
            if let Some(expansion) = expand(
                definition.def_ref,
                &expander,
                ExpanderInput::Attribute {
                    arguments: &arguments,
                    owner: &owner_tokens,
                },
                site,
            ) {
                result.accept(owner, expansion, definition, &expander, site, module, db)?;
                if result.replacement.is_some() {
                    return Ok(result);
                }
            }
        }
        if !derives.is_empty()
            && let Some(owner_tokens) = owner.capture(cfg, &consumed)
        {
            for (definition, expander, site) in derives {
                if let Some(expansion) = expand(
                    definition.def_ref,
                    &expander,
                    ExpanderInput::Derive(&owner_tokens),
                    site,
                ) {
                    result.accept(owner, expansion, definition, &expander, site, module, db)?;
                }
            }
        }
        Ok(result)
    }

    /// Block-local functions share the item matcher. Their imports become known only
    /// after collecting the enclosing body's local declarations.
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
    ) -> Result<(Vec<AttributeExpression>, Vec<ExpanderInputNote>)> {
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
                attribute_definition(
                    &defs,
                    defs.name_resolver()
                        .attribute_scope(module, fallback, path)?,
                    path,
                )
            },
            |id, expander, input, site| {
                runtime.expand_proc_macro(id, expander, input, site, Some(cfg))
            },
        )?;
        let mut expressions = Vec::new();
        if result.replacement.is_none() {
            for expr in result.expressions {
                expressions.extend(expr.syntax(db)?);
            }
        }
        Ok((expressions, result.notes))
    }

    /// A replacement must parse before its declarations or input locations count.
    /// A forwarding attribute can also contribute expressions to the written function body.
    #[allow(clippy::too_many_arguments)]
    fn accept(
        &mut self,
        owner: &OwnerSyntax,
        mut expansion: ExpanderOutput,
        definition: MacroDefinitionView<'_>,
        expander: &ExpanderDefinition,
        site: TtSpan,
        module: ModuleRef,
        db: &QueryContext<'_>,
    ) -> Result<()> {
        let notes = std::mem::take(&mut expansion.notes);
        let roles = std::mem::take(&mut expansion.reads);
        let forwards_function = expansion.forwards_owner && matches!(owner.item, ast::Item::Fn(_));
        if !expansion.forwards_owner {
            let Some(syntax) = expansion.syntax(ExpansionParseKind::Items) else {
                return Ok(());
            };
            // A real macro can use a field to generate names that the expander omitted.
            self.unverified_owner = Some(owner.invocation_site(owner.item.syntax().text_range()));
            let contribution = Contribution {
                syntax,
                name: expander.export.to_string(),
                defining_crate: definition.data.dollar_crate,
                site,
            };
            if expander.kind == ProcMacroKind::Attribute {
                self.replacement = Some(contribution);
            } else {
                self.additions.push(contribution);
            }
        }

        for note in notes {
            if let Some(span) = owner.physical_token(note.token, db)? {
                self.notes.push(ExpanderInputNote::new(
                    module,
                    owner.file,
                    span,
                    definition.def_ref,
                    note,
                ));
            }
        }

        let resolver = InputReadResolver {
            owner,
            module: module.module,
            db,
        };
        let body_expression = |tokens: rg_tt::TopSubtree| ExpanderBodyExpression {
            tokens: tokens.into(),
            site,
            defining_crate: definition.data.dollar_crate,
        };
        for role in roles {
            match role.kind {
                ReadRoleKind::Parameter => {
                    if let Some(read) = resolver.parameter(&role.tokens)? {
                        // A nested function's parameter lives in its body source table.
                        if forwards_function && matches!(module.origin, DefMapRef::Body(_)) {
                            self.expressions.push(body_expression(role.tokens));
                        } else {
                            self.reads.push(read);
                        }
                    }
                }
                ReadRoleKind::Expr if forwards_function => {
                    self.expressions.push(body_expression(role.tokens))
                }
                ReadRoleKind::Expr => resolver.syntax_paths(
                    &role.tokens,
                    ExpansionParseKind::Expr,
                    &mut self.reads,
                )?,
                ReadRoleKind::Type => resolver.syntax_paths(
                    &role.tokens,
                    ExpansionParseKind::Type,
                    &mut self.reads,
                )?,
                ReadRoleKind::ModulePath => resolver.string_path(
                    &role.tokens,
                    ExpanderReadTarget::Module,
                    &mut self.reads,
                )?,
                ReadRoleKind::TypePath => {
                    resolver.string_path(&role.tokens, ExpanderReadTarget::Type, &mut self.reads)?
                }
                ReadRoleKind::ValuePath => resolver.string_path(
                    &role.tokens,
                    ExpanderReadTarget::Value,
                    &mut self.reads,
                )?,
            }
        }
        Ok(())
    }

    /// Keep input locations even if an attribute replaced the declaration. Captured
    /// expressions need the original function's parameter scope, so only attach them
    /// to a body when that function survives all its attributes.
    pub(crate) fn record_inputs(
        &mut self,
        source: ItemSource,
        store: &mut GeneratedItemStore,
        keep_written_item: bool,
    ) {
        let file = source.file_id;
        if keep_written_item {
            store
                .expander_expressions
                .extend(self.expressions.drain(..).map(|expr| (source, expr)));
        }
        if let Some(owner) = self.unverified_owner {
            store.record_unverified_call(owner);
            if let Some(range) = owner.expander_input_range() {
                store
                    .expander_inputs
                    .owners
                    .push((file, Span::from_text_range(range)));
            }
        }
        store.expander_inputs.reads.append(&mut self.reads);
        store.expander_inputs.notes.append(&mut self.notes);
    }
}

pub(crate) struct Contribution {
    pub(crate) syntax: ExpansionSyntax,
    pub(super) name: String,
    pub(crate) defining_crate: CrateRef,
    pub(crate) site: TtSpan,
}
