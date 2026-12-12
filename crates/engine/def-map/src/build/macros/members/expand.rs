use std::{collections::HashSet, rc::Rc};

use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, FileId, ModuleRef, Path};
use rg_item_tree::{
    BuiltinMacroItem, IncludePathExpression, ItemKind, ItemNode, ItemTreeId, ItemTreeRef,
    MacroCallItem, file_declarations,
};
use rg_macro_runtime::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax, MacroExpansionRequest,
    SharedMacroExpansionRuntime, expander_limits,
};
use rg_source::{QueryContext, SourceInput};
use rg_syntax::{AstNode as _, ast};
use rg_text::RustEdition;
use rg_tt::{Span as TtSpan, TopSubtree};
use rg_workspace::{CrateConfig, PackageInput};

use super::{AssociatedItemInput, AssociatedItemSource, ExpandedAssociatedItems};
use crate::{
    CrateResolutionEnv, GeneratedItemStore, GeneratedSourceStore, GeneratedSourceStoreId,
    ItemSource, ItemSourceKind, MacroDefinitionEnv, NameResolver,
    build::macros::{
        ExpanderEvaluation, ItemOrder, MAX_MACRO_EXPANSION_DEPTH, MacroScopeData, OwnerSyntax,
        cfg_select::SelectedCfgArm,
        expander_inputs::ItemMacroInputs,
        generated_tree::GeneratedSourceLowering,
        resolve::{ItemMacroCallee, ItemMacroResolver},
    },
    expander::ExpanderCall,
    macro_copies::ForwardedMacroInputs,
    profile::metric,
};

/// Share one macro cache across this crate's member queries during one Ajika operation.
/// The crate argument groups callers even though constructing the runtime needs no input reads.
/// Each caller still resolves its macro and observes the definition before using the cache.
///
/// `transient` releases the cache at operation end. Compiled macros are keyed by definition ID,
/// so keeping them across source revisions could reuse a body changed by an edit. `returns(ref)`
/// borrows that shared runtime from the operation, including when owners expand in parallel.
#[ajika::query(transient, returns(ref))]
fn member_macro_runtime(
    db: &QueryContext<'_>,
    krate: CrateRef,
) -> ajika::Result<SharedMacroExpansionRuntime> {
    let _ = (db, krate);
    Ok(SharedMacroExpansionRuntime::new())
}

/// One declaration and the context inherited by calls nested inside its expansion.
/// `source` addresses this node's arena; `origin_source` keeps the written declaration from
/// which the expansion chain started, even after generated children receive their own arenas.
struct PendingMember {
    expansion_origin: ExpansionOrigin,
    source: ItemSource,
    item: ItemNode,
    origin_source: ItemTreeRef,
    dollar_crate: Option<CrateRef>,
    order: ItemOrder,
    /// Number of enclosing expansions. Siblings do not consume each other's recursion allowance.
    depth: usize,
    /// Files entered through `include!` on this branch, retained through other macro expansions.
    /// Sibling branches and other owners can still include the same file independently.
    /// Children share this history until another include extends it.
    include_ancestors: Rc<[FileId]>,
}

/// Macro output either reuses source declarations or supplies syntax needing a new source map.
/// Keeping these cases separate preserves the original identities of includes and cfg arms.
enum MemberExpansion<'call> {
    IncludedFile(FileId),
    /// IDs in the parent call's source arena, not newly allocated expansion slots.
    SelectedItems(&'call [ItemTreeId]),
    Generated {
        syntax: ExpansionSyntax,
        call_site: TtSpan,
        macro_input_span: Option<TtSpan>,
        dollar_crate: Option<CrateRef>,
    },
}

impl MemberExpansion<'_> {
    fn from_syntax(
        syntax: ExpansionSyntax,
        export: &str,
        call_site: TtSpan,
        macro_input_span: Option<TtSpan>,
        dollar_crate: Option<CrateRef>,
    ) -> Option<Self> {
        // Malformed item syntax contributes no declarations or generated source slots.
        if syntax.origin.is_from_proc_expander()
            && !syntax
                .parse
                .syntax_node()
                .children()
                .all(|node| ast::AssocItem::can_cast(node.kind()))
        {
            metric::EXPANDER_REJECTED_MEMBER.inc();
            tracing::debug!(
                export,
                ?call_site,
                "expander output is not valid in an impl or trait"
            );
            return None;
        }
        syntax
            .parse
            .parse_errors()
            .is_empty()
            .then_some(Self::Generated {
                syntax,
                call_site,
                macro_input_span,
                dollar_crate,
            })
    }
}

impl AssociatedItemInput {
    /// Expand one owner's member list against the settled module scopes. Members cannot add
    /// module bindings, so this work has no import-resolution fixed point and no mutable DefMap.
    /// New expansions belong to `source_store`; existing sources retain their original identity,
    /// including members whose entire impl was emitted by a module-level macro.
    pub fn expand(
        &self,
        db: &QueryContext<'_>,
        krate: CrateRef,
        source_store: GeneratedSourceStoreId,
        scopes: &ajika::Output<MacroScopeData>,
        target_sources: &ajika::Output<GeneratedSourceStore>,
        env: &(impl CrateResolutionEnv + MacroDefinitionEnv),
    ) -> anyhow::Result<ExpandedAssociatedItems> {
        let Self::Source(input) = self else {
            return Ok(ExpandedAssociatedItems {
                items: Vec::new(),
                sources: GeneratedSourceStore::default(),
                files: Vec::new(),
            });
        };
        let config = CrateConfig::read(db, krate)?;
        MemberExpansionBuilder {
            input,
            db,
            krate,
            scopes,
            target_sources,
            expanders_in_scope: PackageInput::at(krate.package).expanders_in_dependencies(db)?,
            env,
            cfg: config.cfg(),
            edition: config.edition,
            pending: Vec::new(),
            items: Vec::new(),
            generated: GeneratedItemStore::new(source_store),
            files: HashSet::from([input.source.file_id]),
        }
        .build()
    }
}

/// Owns the traversal of one member list. Macro dispatch describes what to insert; enqueuing
/// applies the source, order, and depth rules without changing how the macro was resolved.
struct MemberExpansionBuilder<'a, 'db, E> {
    input: &'a AssociatedItemSource,
    db: &'a QueryContext<'db>,
    krate: CrateRef,
    scopes: &'a ajika::Output<MacroScopeData>,
    target_sources: &'a ajika::Output<GeneratedSourceStore>,
    expanders_in_scope: bool,
    env: &'a E,
    cfg: CfgEvaluator<'a>,
    edition: RustEdition,
    pending: Vec<PendingMember>,
    items: Vec<(ItemSource, ItemNode)>,
    generated: GeneratedItemStore,
    files: HashSet<FileId>,
}

impl<E: CrateResolutionEnv + MacroDefinitionEnv> MemberExpansionBuilder<'_, '_, E> {
    fn build(mut self) -> anyhow::Result<ExpandedAssociatedItems> {
        // This is a stack: push siblings in reverse order so an expansion is fully visited before
        // the following written member. For `methods!(); fn last() {}`, generated functions must
        // precede `last` when semantic lowering allocates their IDs.
        let include_ancestors = Rc::<[FileId]>::default();
        for (index, &id) in self.input.items.iter().enumerate().rev() {
            let source = self.input.source.with_item(id);
            self.pending.push(PendingMember {
                source,
                item: self.input.item(self.db, self.krate, source)?.clone(),
                origin_source: self.input.origin_source,
                dollar_crate: self.input.dollar_crate,
                order: self.input.order.generated_child(index),
                depth: 0,
                expansion_origin: self
                    .input
                    .generated
                    .as_ref()
                    .map_or(ExpansionOrigin::Rust, |s| s.expansion_origin),
                include_ancestors: Rc::clone(&include_ancestors),
            });
        }
        let mut generated_calls = 0;
        while let Some(member) = self.pending.pop() {
            self.db.check_cancelled()?;
            if !self.cfg.is_enabled(&member.item.cfg) {
                continue;
            }
            if member.expansion_origin.is_from_proc_expander()
                && (!member.item.macro_attributes.is_empty()
                    || matches!(member.item.kind, ItemKind::MacroCall(_)))
            {
                generated_calls += 1;
                if generated_calls > expander_limits::MAX_DESCENDANT_CALLS {
                    metric::EXPANDER_REJECTED_LIMIT.inc();
                    if generated_calls == expander_limits::MAX_DESCENDANT_CALLS + 1 {
                        tracing::debug!(source = ?member.source, "member expansion call limit reached");
                    }
                    continue;
                }
            }
            if self.expanders_in_scope
                && !member.item.macro_attributes.is_empty()
                && member.depth < MAX_MACRO_EXPANSION_DEPTH
                && self.expand_attributes(&member)?
            {
                continue;
            }
            match &member.item.kind {
                ItemKind::Function(_) | ItemKind::TypeAlias(_) | ItemKind::Const(_) => {
                    self.items.push((member.source, member.item));
                }
                ItemKind::MacroCall(call) => {
                    // Both the rule's reads and the generated members can refer to arguments
                    // passed through a parent expansion.
                    let forwarding = call.input.as_ref().and_then(|input| {
                        ForwardedMacroInputs::new(member.source, self.krate, &input.forwarded)
                    });
                    let expansion = self.expand_macro(&member, call, forwarding.as_ref())?;
                    if matches!(member.source.kind, ItemSourceKind::ItemTree(_))
                        && !matches!(
                            expansion,
                            Some(
                                MemberExpansion::Generated { .. }
                                    | MemberExpansion::SelectedItems(_)
                            )
                        )
                        && let Some(input) = &call.input
                    {
                        self.generated.record_unverified_call(input.call_site);
                    }
                    if let Some(expansion) = expansion {
                        self.enqueue_expansion(&member, forwarding.as_ref(), expansion)?;
                    }
                }
                _ => {}
            }
        }
        // This becomes a persisted output: hash iteration order must not look like a file change.
        let mut files: Vec<_> = self.files.into_iter().collect();
        files.sort_unstable();
        Ok(ExpandedAssociatedItems {
            items: self.items,
            sources: self.generated.publish_sources(self.db)?,
            files,
        })
    }

    /// Method attributes run in the owning module, just like free-function attributes.
    /// Forwarding keeps the original body ID. Replacement members enter this owner's stack.
    fn expand_attributes(&mut self, member: &PendingMember) -> anyhow::Result<bool> {
        let module = ModuleRef::krate(self.krate, self.input.module);
        let resolver = NameResolver::new(self.env);
        if ExpanderEvaluation::without_rule(&member.item, self.db, self.cfg, |path| {
            Ok(resolver.attribute_definition(module, path)?)
        })?
        .is_some()
        {
            return Ok(false);
        }
        let generated = match member.source.kind {
            ItemSourceKind::Generated(id)
                if id.source_store() == GeneratedSourceStoreId::Target =>
            {
                self.target_sources
                    .value_ref(self.db)?
                    .owner_expansion(self.db, id.source())?
            }
            ItemSourceKind::Generated(id) => self
                .generated
                .source(id.source())
                .and_then(|data| data.expansion.as_ref()),
            _ => None,
        };
        let Some(owner) = OwnerSyntax::open(
            member.source,
            member.item.location,
            self.db,
            self.krate,
            self.edition,
            generated,
        )?
        else {
            return Ok(false);
        };
        let runtime = member_macro_runtime(self.db, self.krate)?;
        let mut outcome = ExpanderEvaluation::run(
            &owner,
            module,
            member.dollar_crate,
            true,
            self.db,
            self.cfg,
            |path| Ok(resolver.attribute_definition(module, path)?),
            |id, rule| runtime.expander(id, rule),
        )?;
        let replacement = outcome.replacement.take().and_then(|contribution| {
            MemberExpansion::from_syntax(
                contribution.syntax,
                &contribution.name,
                contribution.site,
                contribution.macro_input_span,
                Some(contribution.defining_crate),
            )
        });
        // Output that cannot appear in an impl or trait leaves the written member and its
        // function inputs in place.
        outcome.record_inputs(member.source, &mut self.generated, replacement.is_none());
        if let Some(replacement) = replacement {
            self.enqueue_expansion(member, None, replacement)?;
            return Ok(true);
        }
        for contribution in outcome.additions.into_iter().rev() {
            let Some(expansion) = MemberExpansion::from_syntax(
                contribution.syntax,
                &contribution.name,
                contribution.site,
                contribution.macro_input_span,
                Some(contribution.defining_crate),
            ) else {
                // Invalid output for an impl or trait leaves its original member visible.
                return Ok(false);
            };
            self.enqueue_expansion(member, None, expansion)?;
        }
        Ok(false)
    }

    /// Resolve and expand one call without changing the traversal. `None` means there is no usable
    /// expansion; query failures still propagate to the caller.
    fn expand_macro<'call>(
        &mut self,
        member: &PendingMember,
        call: &'call MacroCallItem,
        forwarding: Option<&ForwardedMacroInputs>,
    ) -> anyhow::Result<Option<MemberExpansion<'call>>> {
        let Some(input) = &call.input else {
            return Ok(None);
        };
        let Some(path_text) = call.path.as_deref().or(call.callee.as_deref()) else {
            return Ok(None);
        };
        let Some(args) = input.args.as_ref() else {
            return Ok(None);
        };
        let Some(path) = Path::from_text(path_text, input.path_crate.or(member.dollar_crate))
        else {
            return Ok(None);
        };
        // Ordinary written members do not observe macro scopes. Acquire them only after
        // this owner actually reaches a call that needs name resolution.
        let resolver =
            ItemMacroResolver::new(self.env, self.krate, self.scopes.value_ref(self.db)?);
        let Some(resolved) = resolver.resolve(self.input.module, &member.order, &path)? else {
            return Ok(None);
        };
        if member.depth >= MAX_MACRO_EXPANSION_DEPTH {
            tracing::warn!(%path_text, "associated macro expansion reached recursion limit");
            return Ok(None);
        }

        let definition = resolved.definition;
        let syntax = match resolved.callee(self.db)? {
            ItemMacroCallee::NoItemExpansion => return Ok(None),
            ItemMacroCallee::Include if member.expansion_origin.is_from_proc_expander() => {
                return Ok(None);
            }
            ItemMacroCallee::Include => {
                let file = self.include_file(member.source.file_id, call, args)?;
                return Ok(file.map(MemberExpansion::IncludedFile));
            }
            ItemMacroCallee::CfgSelect => {
                // A selected arm keeps the enclosing `$crate` and the original call site.
                let arm = SelectedCfgArm::select(
                    call.builtin.as_ref(),
                    args,
                    self.cfg,
                    member.expansion_origin,
                );
                return Ok(arm.and_then(|arm| match arm {
                    SelectedCfgArm::Lowered(items) => Some(MemberExpansion::SelectedItems(items)),
                    SelectedCfgArm::Generated(syntax) => MemberExpansion::from_syntax(
                        syntax,
                        definition.local_def.name.as_str(),
                        input.call_site,
                        None,
                        member.dollar_crate,
                    ),
                }));
            }
            ItemMacroCallee::ProcExpander(rule) => {
                let runtime = member_macro_runtime(self.db, self.krate)?;
                let (syntax, inputs) = ItemMacroInputs::from_bang(
                    ExpanderCall::items(&rule, input.call_site),
                    runtime.expander(definition.def_ref, &rule),
                    args,
                    self.cfg,
                    ModuleRef::krate(self.krate, self.input.module),
                    forwarding,
                    definition.def_ref,
                );
                inputs.record_into(&mut self.generated.expander_inputs);
                syntax
            }
            ItemMacroCallee::Declarative(declarative) => member_macro_runtime(self.db, self.krate)?
                .expand(MacroExpansionRequest {
                    expansion_origin: member.expansion_origin,
                    def_ref: definition.def_ref,
                    definition: declarative,
                    path_text,
                    args,
                    call_site: input.call_site,
                    parse_kind: ExpansionParseKind::Items,
                }),
        };
        Ok(syntax.and_then(|syntax| {
            MemberExpansion::from_syntax(
                syntax,
                definition.local_def.name.as_str(),
                input.call_site,
                None,
                Some(definition.data.dollar_crate),
            )
        }))
    }

    /// Resolve an include relative to its invocation. The readability probe also records failed
    /// reads, so a later source update can invalidate an include that contributed no members.
    fn include_file(
        &self,
        origin_file: FileId,
        call: &MacroCallItem,
        args: &TopSubtree,
    ) -> anyhow::Result<Option<FileId>> {
        let path = match &call.builtin {
            Some(BuiltinMacroItem::Include { path }) => Some(path.clone()),
            _ => IncludePathExpression::from_macro_arguments(args, self.edition),
        };
        let Some(path) = path else { return Ok(None) };
        let origin = origin_file.path(&self.db.interner())?;
        let generated_paths = PackageInput::at(self.krate.package).generated_sources(self.db)?;
        let Some(path) = path.resolve(&origin, generated_paths.as_ref()) else {
            return Ok(None);
        };
        let Some(file) = SourceInput::file_at(self.db, &path)? else {
            return Ok(None);
        };
        Ok(SourceInput::is_readable(self.db, file)?.then_some(file))
    }

    /// Splice children ahead of the next sibling. Includes start their own written provenance;
    /// selected cfg items keep their arena, while generated syntax gets an owner-local source map.
    fn enqueue_expansion(
        &mut self,
        parent: &PendingMember,
        forwarding: Option<&ForwardedMacroInputs>,
        expansion: MemberExpansion<'_>,
    ) -> anyhow::Result<()> {
        match expansion {
            MemberExpansion::IncludedFile(file) => {
                // Stop a recursive include before it contributes another copy of its members.
                if parent.include_ancestors.contains(&file) {
                    return Ok(());
                }
                let include_ancestors: Rc<[FileId]> = parent
                    .include_ancestors
                    .iter()
                    .copied()
                    .chain([file])
                    .collect();

                // Included text starts a written source chain. It does not inherit the definition
                // crate used to interpret `$crate` in the macro that emitted the include call.
                self.files.insert(file);
                let tree = file_declarations(self.db, self.krate.package, file)?
                    .items
                    .value_ref(self.db)?;
                for (index, &id) in tree.top_level.iter().enumerate().rev() {
                    let written = ItemTreeRef {
                        file_id: file,
                        item: id,
                    };
                    self.pending.push(PendingMember {
                        source: written.into(),
                        item: tree.items[id].clone(),
                        origin_source: written,
                        dollar_crate: None,
                        order: parent.order.generated_child(index),
                        depth: parent.depth + 1,
                        expansion_origin: parent.expansion_origin,
                        include_ancestors: Rc::clone(&include_ancestors),
                    });
                }
            }
            MemberExpansion::SelectedItems(ids) => {
                for (index, &id) in ids.iter().enumerate().rev() {
                    let source = parent.source.with_item(id);
                    self.pending.push(PendingMember {
                        source,
                        item: self.input.item(self.db, self.krate, source)?.clone(),
                        origin_source: parent.origin_source,
                        dollar_crate: parent.dollar_crate,
                        order: parent.order.generated_child(index),
                        depth: parent.depth + 1,
                        expansion_origin: parent.expansion_origin,
                        include_ancestors: Rc::clone(&parent.include_ancestors),
                    });
                }
            }
            MemberExpansion::Generated {
                syntax,
                call_site,
                macro_input_span,
                dollar_crate,
            } => {
                let expansion_origin = syntax.origin;
                let data = GeneratedSourceLowering::lower(
                    parent.origin_source,
                    parent.source.file_id,
                    call_site,
                    macro_input_span,
                    dollar_crate,
                    syntax,
                    forwarding,
                )?;
                let source_id = self.generated.alloc_source(data);
                let data = self
                    .generated
                    .source(source_id)
                    .expect("new expansion source exists");
                for (index, &id) in data.top_level.iter().enumerate().rev() {
                    self.pending.push(PendingMember {
                        source: ItemSource::generated(
                            parent.source.file_id,
                            self.generated.item_ref(source_id, id),
                        ),
                        item: data.items[id].clone(),
                        origin_source: parent.origin_source,
                        dollar_crate,
                        order: parent.order.generated_child(index),
                        depth: parent.depth + 1,
                        expansion_origin,
                        include_ancestors: Rc::clone(&parent.include_ancestors),
                    });
                }
            }
        }
        Ok(())
    }
}
