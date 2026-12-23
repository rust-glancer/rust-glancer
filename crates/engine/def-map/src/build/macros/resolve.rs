//! Resolves macro-call paths against the current def-map scope snapshot.
//!
//! Macro resolution mostly reuses normal path resolution, but single-segment calls need direct
//! macro-namespace lookup so locally imported macros can shadow builtin names.

use std::sync::Arc;

use anyhow::Result;
use rg_ir_model::{BodySource, CrateRef, DefId, DefMapRef, LocalDefRef, ModuleId, ModuleRef, Path};
use rg_item_tree::BuiltinMacroKind;
use rg_macro_runtime::DeclarativeMacroDefinition;
use rg_proc_macro_expander::ExpanderDefinition;
use rg_source::QueryContext;
use rg_text::Name;

use super::{ItemOrder, MacroScopeData};
use crate::{
    CrateResolutionEnv, MacroDefinitionEnv, MacroDefinitionView, NameBinding, NameResolver,
};

impl MacroScopeData {
    /// Resolve an unqualified call such as `current!(editor)` in a body. A `#[macro_use]`
    /// module contributes to textual scope, while an extern crate supplies a fallback.
    pub(crate) fn resolve_body_macro<'a>(
        &'a self,
        db: &QueryContext<'_>,
        env: &'a (impl CrateResolutionEnv + MacroDefinitionEnv),
        module: ModuleRef,
        source: BodySource,
        name: &Name,
    ) -> Result<Option<MacroDefinitionView<'a>>> {
        if let Some(local_def) = self
            .textual_macro_scopes
            .resolve_in_body(db, env, module, source, name)?
        {
            return Ok(env.macro_definition_view(DefId::Local(LocalDefRef {
                origin: module.origin,
                local_def,
            }))?);
        }

        // Body lookup also checks bindings in enclosing modules. A direct macro_rules!
        // definition that missed the textual cutoff must not come back through this lookup.
        let modules = self.textual_macro_scopes.ancestors(module);
        let bindings =
            NameResolver::new(env).visible_unqualified_macro_bindings(module, modules, name)?;
        if let Some(binding) = bindings
            .module_scope
            .filter(|binding| !(binding.is_direct_only() && binding.has_direct_macro_rules()))
            .or(bindings.standard_prelude)
        {
            return Ok(env.macro_definition_view(binding.def)?);
        }

        let resolver = ItemMacroResolver::new(env, module.origin.origin_crate(), self);
        Ok(resolver
            .resolve_macro_use_extern_crate_fallback(name)?
            .map(|resolved| resolved.definition))
    }
}

/// Macro definition resolved through the ordinary macro namespace.
pub(super) struct ResolvedMacroDefinition<'a> {
    pub(super) definition: MacroDefinitionView<'a>,
    pub(super) order: Option<&'a ItemOrder>,
    pub(super) direct_only: bool,
}

impl<'a> ResolvedMacroDefinition<'a> {
    /// Once lookup has selected a definition, decide what it can expand in item position.
    /// A proc macro without a registry rule stays visible even though it produces no items.
    pub(super) fn callee(&self, db: &QueryContext<'_>) -> Result<ItemMacroCallee<'a>> {
        let callee = match self.definition.data.builtin {
            Some(BuiltinMacroKind::Include) => ItemMacroCallee::Include,
            Some(BuiltinMacroKind::CfgSelect) => ItemMacroCallee::CfgSelect,
            Some(
                BuiltinMacroKind::Expr(_)
                | BuiltinMacroKind::Derive(_)
                | BuiltinMacroKind::IgnoredByDefMap
                | BuiltinMacroKind::Unsupported,
            ) => ItemMacroCallee::NoItemExpansion,
            None => match self.definition.declarative_definition() {
                Some(definition) => ItemMacroCallee::Declarative(definition),
                None => self.definition.expander_definition(db)?.map_or(
                    ItemMacroCallee::NoItemExpansion,
                    ItemMacroCallee::ProcExpander,
                ),
            },
        };
        Ok(callee)
    }
}

/// The expansion paths supported for a bang call in a module, trait, or impl.
pub(super) enum ItemMacroCallee<'a> {
    Include,
    CfgSelect,
    Declarative(DeclarativeMacroDefinition<'a>),
    ProcExpander(Arc<ExpanderDefinition>),
    NoItemExpansion,
}

impl ItemMacroCallee<'_> {
    pub(super) fn can_expand_items(&self) -> bool {
        !matches!(self, Self::NoItemExpansion)
    }
}

/// Applies item-shaped macro lookup rules on top of ordinary path resolution.
///
/// Macro calls are mostly path-shaped, but one-segment calls have extra Rust-specific behavior:
/// textual `macro_rules!` definitions can shadow namespace bindings, legacy `#[macro_use]` imports
/// are a fallback, and resolved compiler builtin definitions need to carry their builtin identity
/// into expansion dispatch. This resolver keeps that policy together while reusing `NameResolver`
/// for the ordinary namespace work.
pub(super) struct ItemMacroResolver<'a, E: ?Sized> {
    env: &'a E,
    crate_ref: CrateRef,
    scopes: &'a MacroScopeData,
}

impl<'a, E> ItemMacroResolver<'a, E>
where
    E: CrateResolutionEnv + MacroDefinitionEnv + ?Sized,
{
    pub(super) fn new(env: &'a E, crate_ref: CrateRef, scopes: &'a MacroScopeData) -> Self {
        Self {
            env,
            crate_ref,
            scopes,
        }
    }

    /// Find the selected macro definition visible at a call.
    pub(super) fn resolve(
        &self,
        module: ModuleId,
        order: &ItemOrder,
        path: &Path,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        if let Some(name) = path.relative_single_name() {
            // Unqualified calls have special `macro_rules!` textual visibility before they behave
            // like ordinary macro-namespace lookups.
            return self.resolve_single_name_macro(module, order, name);
        }

        // Qualified calls follow ordinary path resolution for the prefix, then keep the final macro
        // binding so order filtering can distinguish direct definitions from exports/imports.
        let binding = NameResolver::new(self.env)
            .macro_binding(ModuleRef::krate(self.crate_ref, module), path)?;
        self.resolve_scope_macro_binding(module, order, binding)
    }

    /// Resolves one-segment macro calls with Rust's `macro_rules!` lookup order.
    fn resolve_single_name_macro(
        &self,
        module: ModuleId,
        order: &ItemOrder,
        name: &Name,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        // Textual `macro_rules!` scope shadows ordinary macro bindings. This covers the
        // source-order behavior that cannot be represented by a normal module-scope map.
        if let Some(local_def) = self
            .scopes
            .textual_macro_scopes
            .resolve(module, name, Some(order))
        {
            let def = DefId::Local(LocalDefRef {
                origin: DefMapRef::Crate(self.crate_ref),
                local_def,
            });
            if let Some(resolved) = self.macro_record_for_def(def, true)? {
                return Ok(Some(resolved));
            }
        }

        if let Some(resolved) = self.resolve_scope_macro(module, order, name)? {
            return Ok(Some(resolved));
        }

        self.resolve_macro_use_extern_crate_fallback(name)
    }

    /// Resolves macros from the current module or selected standard prelude.
    fn resolve_scope_macro(
        &self,
        module: ModuleId,
        order: &ItemOrder,
        name: &Name,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        let importing_module = ModuleRef {
            origin: DefMapRef::Crate(self.crate_ref),
            module,
        };
        let bindings = NameResolver::new(self.env).visible_unqualified_macro_bindings(
            importing_module,
            [importing_module],
            name,
        )?;

        let module_scope =
            self.resolve_scope_macro_binding(module, order, bindings.module_scope)?;
        if module_scope.is_some() {
            return Ok(module_scope);
        }

        self.resolve_scope_macro_binding(module, order, bindings.standard_prelude)
    }

    /// Consults legacy `#[macro_use] extern crate` imports after ordinary unqualified lookup fails.
    fn resolve_macro_use_extern_crate_fallback(
        &self,
        name: &Name,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        // `#[macro_use] extern crate` conflicts prefer the last declaration. Collection keeps
        // source order even when a macro emits an import after written items were collected.
        for macro_use in self.scopes.macro_use_imports.iter().rev() {
            if !macro_use.selector.allows(name) {
                continue;
            }

            let import_owner = ModuleRef {
                origin: DefMapRef::Crate(self.crate_ref),
                module: macro_use.module,
            };
            if let Some(binding) = NameResolver::new(self.env).visible_macro_binding(
                import_owner,
                macro_use.source_module,
                name,
            )? {
                // Treat the fallback as an import-like binding. The source binding may be direct
                // inside the exporting crate, but macro-use lookup is not source-order sensitive in
                // the caller.
                if let Some(resolved) = self.macro_record_for_def(binding.def, false)? {
                    return Ok(Some(resolved));
                }
            }
        }

        Ok(None)
    }

    fn resolve_scope_macro_binding(
        &self,
        module: ModuleId,
        order: &ItemOrder,
        binding: Option<NameBinding>,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        let Some(binding) = binding else {
            return Ok(None);
        };
        Ok(self.macro_record_for_binding(&binding)?.filter(|resolved| {
            Self::macro_definition_is_visible_by_order(resolved, self.crate_ref, module, order)
        }))
    }

    /// Converts a resolved macro binding into the payload needed by expansion.
    fn macro_record_for_binding(
        &self,
        binding: &NameBinding,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        self.macro_record_for_def(binding.def, binding.is_direct_only())
    }

    /// Converts a resolved definition id into the macro payload needed by expansion.
    fn macro_record_for_def(
        &self,
        def: DefId,
        direct_only: bool,
    ) -> Result<Option<ResolvedMacroDefinition<'a>>> {
        let Some(payload) = MacroDefinitionEnv::macro_definition_view(self.env, def)? else {
            return Ok(None);
        };
        // Textual order matters only inside the active crate. External definitions belong to
        // completed dependencies, whose source-order worklists have already been discarded.
        let order = if payload.def_ref.origin == DefMapRef::Crate(self.crate_ref) {
            self.scopes
                .macro_definitions
                .get(&payload.def_ref.local_def)
                .map(|record| &record.order)
        } else {
            None
        };

        Ok(Some(ResolvedMacroDefinition {
            definition: payload,
            order,
            direct_only,
        }))
    }

    /// Filters ordinary namespace candidates that are textually later than the call site.
    fn macro_definition_is_visible_by_order(
        macro_: &ResolvedMacroDefinition<'_>,
        crate_ref: CrateRef,
        module: ModuleId,
        order: &ItemOrder,
    ) -> bool {
        if !macro_.direct_only {
            return true;
        }

        !(macro_.definition.def_ref.origin == DefMapRef::Crate(crate_ref)
            && macro_.definition.local_def.module == module
            && macro_
                .order
                .is_some_and(|definition_order| definition_order > order))
    }
}
