//! Source-order visibility for legacy `macro_rules!` definitions.
//!
//! Item-scope bindings answer which macros a module contains. Textual lookup additionally needs
//! to know which definitions precede a call, including where a child module was declared. Keep
//! that ordering separate from ordinary namespace lookup so deferred members can reuse it.

use std::collections::HashMap;

use rg_ir_model::{LocalDefId, ModuleId};
use rg_item_tree::MacroUseSelector;
use rg_text::Name;
use wincode::{SchemaRead, SchemaWrite};

use super::ItemOrder;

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

    /// Look up a call in its module first. Each time we move to a parent,
    /// the child's declaration becomes the new cutoff for visible macros.
    pub(super) fn resolve(
        &self,
        mut module: ModuleId,
        name: &Name,
        order: &ItemOrder,
    ) -> Option<LocalDefId> {
        let mut before = order;
        loop {
            if let Some(def) = self.latest_in_module(module, name, Some(before)) {
                return Some(def);
            }
            let declaration = self.module_declarations.get(&module)?;
            module = declaration.parent;
            before = &declaration.order;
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
