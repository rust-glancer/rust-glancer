//! Source-order visibility for legacy `macro_rules!` definitions.
//!
//! Item-scope bindings answer which macros a module contains. Textual lookup additionally needs
//! to know which definitions precede a call, including where a child module was declared. Keep
//! that ordering separate from ordinary namespace lookup so deferred members can reuse it.

use std::{collections::HashMap, iter};

use rg_ir_model::{BodySource, LocalDefId, ModuleId, ModuleRef};
use rg_item_tree::{ItemKind, MacroUseSelector, ModuleSource, file_declarations};
use rg_source::QueryContext;
use rg_text::Name;
use wincode::{SchemaRead, SchemaWrite};

use super::ItemOrder;
use crate::{ItemSourceKind, ModuleOrigin, NameResolutionEnv};

/// Every child can see macros defined before its declaration in the parent.
/// Only a `#[macro_use]` child also supplies macros to its parent.
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(crate) struct TextualMacroScopes {
    scopes: HashMap<ModuleId, TextualMacroScope>,
    module_declarations: HashMap<ModuleId, ModuleDeclaration>,
}

impl TextualMacroScopes {
    pub(crate) fn record_definition(
        &mut self,
        module: ModuleId,
        name: Name,
        local_def: LocalDefId,
        order: ItemOrder,
    ) {
        self.scopes
            .entry(module)
            .or_default()
            .definitions
            .entry(name)
            .or_default()
            .push(TextualMacroDefinition { local_def, order });
    }

    /// Remember which children supply macros. An attribute or a macro call can
    /// add definitions to a child after we finish walking its written items.
    pub(crate) fn record_module_declaration(
        &mut self,
        parent: ModuleId,
        child: ModuleId,
        order: ItemOrder,
        macro_use: Option<MacroUseSelector>,
    ) {
        self.module_declarations
            .insert(child, ModuleDeclaration { parent, order });
        if let Some(selector) = macro_use {
            self.scopes
                .entry(parent)
                .or_default()
                .macro_use_children
                .push((child, selector));
        }
    }

    /// Start in the calling module and stop walking as soon as lookup finds a binding.
    pub(super) fn ancestors(&self, module: ModuleRef) -> impl Iterator<Item = ModuleRef> {
        iter::successors(Some(module), |scope| {
            let declaration = self.module_declarations.get(&scope.module)?;
            Some(ModuleRef {
                module: declaration.parent,
                ..*scope
            })
        })
    }

    /// A body call has a source position rather than the item order used during collection.
    /// Find the enclosing item in the same list the collector walked. For example, all
    /// methods in an impl see the macros preceding the impl.
    pub(super) fn resolve_in_body(
        &self,
        db: &QueryContext<'_>,
        env: &(impl NameResolutionEnv + ?Sized),
        module: ModuleRef,
        source: BodySource,
        name: &Name,
    ) -> anyhow::Result<Option<LocalDefId>> {
        // Parent modules already have a cutoff at the child's declaration. Only open this
        // file's items when a definition or import in the calling module can affect lookup.
        let mut before = None;
        if self.scopes.get(&module.module).is_some_and(|scope| {
            scope.definitions.contains_key(name)
                || scope
                    .macro_use_children
                    .iter()
                    .any(|(_, selector)| selector.allows(name))
        }) && let Some(data) = env.module_metadata(module)?
        {
            let file = source.file_id;
            let declarations = file_declarations(db, module.origin.origin_crate().package, file)?;
            let tree = declarations.items.value_ref(db)?;
            let items = match data.origin {
                ModuleOrigin::Root { file_id }
                | ModuleOrigin::OutOfLine {
                    definition_file: Some(file_id),
                    ..
                } if *file_id == file => Some(&tree.top_level),
                ModuleOrigin::Inline {
                    declaration_source, ..
                } if declaration_source.file_id == file
                    && let ItemSourceKind::ItemTree(item) = declaration_source.kind
                    && let Some(node) = tree.item(item.item)
                    && let ItemKind::Module(module) = &node.kind
                    && let ModuleSource::Inline { items } = &module.source =>
                {
                    Some(items)
                }
                _ => None,
            };
            // Generated modules and included fragments need not have a corresponding list
            // in this file. In that case use the end of the module as an approximation.
            if let Some(items) = items {
                let sources = declarations.sources.value_ref(db)?;
                // Use the next written item as the cutoff. A single invocation can emit
                // both a macro definition and a function that uses it. They share the
                // invocation's position, so include its expansion in the search.
                let index = items.partition_point(|&id| {
                    sources
                        .get(tree.items[id].location)
                        .is_some_and(|span| span.start <= source.span.start)
                });
                before = Some(ItemOrder::real(index));
            }
        }
        Ok(self.resolve(module.module, name, before.as_ref()))
    }

    /// Look up a call in its module first. Each time we move to a parent,
    /// the child's declaration becomes the new cutoff for visible macros.
    pub(super) fn resolve(
        &self,
        mut module: ModuleId,
        name: &Name,
        order: Option<&ItemOrder>,
    ) -> Option<LocalDefId> {
        let mut before = order;
        loop {
            if let Some(def) = self.latest_in_module(module, name, before) {
                return Some(def);
            }
            let declaration = self.module_declarations.get(&module)?;
            module = declaration.parent;
            before = Some(&declaration.order);
        }
    }

    /// A `#[macro_use]` import sees the end of the child, including its own
    /// imports. Stay inside that subtree so we never follow the link back up.
    fn latest_in_module(
        &self,
        module: ModuleId,
        name: &Name,
        before: Option<&ItemOrder>,
    ) -> Option<LocalDefId> {
        let scope = self.scopes.get(&module)?;
        let visible = |order: &ItemOrder| before.is_none_or(|boundary| order < boundary);
        let mut latest = scope
            .definitions
            .get(name)
            .into_iter()
            .flatten()
            .filter(|definition| visible(&definition.order))
            .max_by_key(|definition| &definition.order)
            .map(|definition| (&definition.order, definition.local_def));

        // Compare the position of `#[macro_use] mod child;` with the latest
        // match so far. Definitions inside the child have their own ordering.
        for (child, selector) in &scope.macro_use_children {
            let order = &self.module_declarations[child].order;
            if !visible(order) || latest.is_some_and(|(best, _)| best >= order) {
                continue;
            }
            if selector.allows(name)
                && let Some(def) = self.latest_in_module(*child, name, None)
            {
                latest = Some((order, def));
            }
        }
        latest.map(|(_, def)| def)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct ModuleDeclaration {
    parent: ModuleId,
    order: ItemOrder,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct TextualMacroScope {
    definitions: HashMap<Name, Vec<TextualMacroDefinition>>,
    macro_use_children: Vec<(ModuleId, MacroUseSelector)>,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct TextualMacroDefinition {
    local_def: LocalDefId,
    order: ItemOrder,
}
