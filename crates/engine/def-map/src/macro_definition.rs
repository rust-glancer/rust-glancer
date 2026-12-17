//! Macro definitions retained for lookup and expansion before and after freezing.
//!
//! A local definition gives a macro its name, module, visibility, and source identity. The payload
//! here adds its token trees or proc-macro implementation and `$crate` origin. The view
//! combines those records for both construction-time item expansion and frozen body expansion.

use std::{path::Path, sync::Arc};

use rg_builtin_proc_macros::BuiltinProcMacro;
use rg_ir_model::{CrateRef, LocalDefId, LocalDefRef, ProcMacroKind};
use rg_item_tree::{BuiltinMacroKind, Documentation, MacroDefinitionItem};
use rg_macro_runtime::DeclarativeMacroDefinition;
use rg_proc_macro_expander::{ExpanderDefinition, ExpanderDescriptionId};
use rg_source::{QueryContext, SourceInput};
use rg_std::{MemorySize, Shrink};
use rg_text::Name;
use rg_tt::TopSubtree;
use rg_workspace::ExpanderDefinitionInput;
use wincode::{SchemaRead, SchemaWrite};

use crate::{LocalDefData, LocalDefKind};

/// Macro definition facts retained after def-map freezing.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct MacroDefinitionData {
    /// Crate that `$crate` inside this macro body should resolve to when expanded.
    pub dollar_crate: CrateRef,
    /// User-facing documentation attached to the macro definition item.
    pub docs: Option<Documentation>,
    /// Compiler hook that should run instead of declarative expansion, if any.
    pub builtin: Option<BuiltinMacroKind>,
    /// Source-syntax family in which this macro name can be used.
    pub kind: MacroDefinitionKind,
    #[shrink(skip)]
    pub payload: MacroDefinitionPayload,
}

impl MacroDefinitionData {
    pub fn from_item(
        item: &MacroDefinitionItem,
        docs: Option<Documentation>,
        dollar_crate: CrateRef,
    ) -> Self {
        let builtin = Self::builtin_from_item(item);
        Self {
            dollar_crate,
            docs,
            builtin,
            // Core spells compiler hooks as macro declarations, but derives must not be offered
            // as function-like invocations such as `Clone!(...)`.
            kind: if matches!(builtin, Some(BuiltinMacroKind::Derive(_))) {
                MacroDefinitionKind::Derive
            } else {
                MacroDefinitionKind::Invocation
            },
            payload: MacroDefinitionPayload::from_item(item),
        }
    }

    pub fn from_proc_macro(
        kind: ProcMacroKind,
        helper_attrs: Vec<Name>,
        implementation: LocalDefId,
        docs: Option<Documentation>,
        dollar_crate: CrateRef,
    ) -> Self {
        Self {
            dollar_crate,
            docs,
            builtin: None,
            kind: kind.into(),
            payload: MacroDefinitionPayload::ProcMacro {
                helper_attrs,
                implementation,
            },
        }
    }

    /// Returns the ordinary function identity that implements this exported proc macro.
    ///
    /// The function and macro occupy different namespaces and remain different definitions. This
    /// link exists for source navigation; it must not make the macro definition a semantic
    /// function itself.
    pub fn proc_macro_implementation(&self) -> Option<LocalDefId> {
        match &self.payload {
            MacroDefinitionPayload::ProcMacro { implementation, .. } => Some(*implementation),
            MacroDefinitionPayload::MacroRules { .. } | MacroDefinitionPayload::MacroDef { .. } => {
                None
            }
        }
    }

    fn builtin_from_item(item: &MacroDefinitionItem) -> Option<BuiltinMacroKind> {
        match item {
            MacroDefinitionItem::MacroRules { attrs, .. } => attrs.builtin,
            MacroDefinitionItem::MacroDef { attrs, .. } => attrs.builtin,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum MacroDefinitionKind {
    Invocation,
    Attribute,
    Derive,
}

impl From<ProcMacroKind> for MacroDefinitionKind {
    fn from(kind: ProcMacroKind) -> Self {
        match kind {
            ProcMacroKind::FunctionLike => Self::Invocation,
            ProcMacroKind::Attribute => Self::Attribute,
            ProcMacroKind::Derive => Self::Derive,
        }
    }
}

/// What the defining crate provides for this macro. Declarative macros supply their
/// tokens. A procedural macro supplies its implementation function and the names of any derive
/// helper attributes.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub enum MacroDefinitionPayload {
    MacroRules {
        #[memsize(scope = "body")]
        #[shrink(skip)]
        body: Option<TopSubtree>,
    },
    MacroDef {
        #[shrink(skip)]
        args: Option<TopSubtree>,
        #[shrink(skip)]
        body: Option<TopSubtree>,
    },
    /// Proc macros are visible definitions, but rust-glancer never executes their host code.
    ///
    /// The implementation is an ordinary value-namespace function inside the defining crate. It
    /// stays separate from the exported macro identity so semantic lowering and downstream lookup
    /// cannot accidentally treat the macro as a callable function.
    ProcMacro {
        helper_attrs: Vec<Name>,
        implementation: LocalDefId,
    },
}

impl MacroDefinitionPayload {
    fn from_item(item: &MacroDefinitionItem) -> Self {
        match item {
            MacroDefinitionItem::MacroRules { body, .. } => Self::MacroRules { body: body.clone() },
            MacroDefinitionItem::MacroDef {
                args,
                body,
                attrs: _,
            } => Self::MacroDef {
                args: args.clone(),
                body: body.clone(),
            },
        }
    }
}

/// Borrowed macro-definition facts selected from a resolved `DefId`.
///
/// Macro resolution often starts from a scope binding, but expansion also needs the local
/// definition's module/source metadata and the retained token-tree payload. This view keeps those
/// borrowed pieces together without making every caller repeat the "is this really a macro"
/// check.
#[derive(Debug, Clone, Copy)]
pub struct MacroDefinitionView<'a> {
    /// Stable identity used for cache keys and duplicate-candidate collapse.
    pub def_ref: LocalDefRef,
    /// The ordinary local definition record that owns visibility, module, and source facts.
    pub local_def: &'a LocalDefData,
    /// Retained macro body, builtin identity, and edition data used by expansion.
    pub data: &'a MacroDefinitionData,
}

impl<'a> MacroDefinitionView<'a> {
    /// Build a view only when the local definition kind agrees with the retained macro payload.
    pub fn new(
        def_ref: LocalDefRef,
        local_def: &'a LocalDefData,
        data: &'a MacroDefinitionData,
    ) -> Option<Self> {
        if local_def.kind != LocalDefKind::MacroDefinition {
            return None;
        }

        Some(Self {
            def_ref,
            local_def,
            data,
        })
    }

    /// True for a macro exported by a proc-macro crate, whether or not a registry
    /// rule is available for it.
    pub fn is_proc_macro(self) -> bool {
        matches!(&self.data.payload, MacroDefinitionPayload::ProcMacro { .. })
    }

    /// Names in the derive macro's `attributes(...)` list.
    pub fn helper_attrs(self) -> &'a [Name] {
        match &self.data.payload {
            MacroDefinitionPayload::ProcMacro { helper_attrs, .. } => helper_attrs,
            _ => &[],
        }
    }

    /// Register the selected rule as an input of the query that actually uses this export.
    pub fn expander_definition(
        self,
        db: &QueryContext<'_>,
    ) -> ajika::Result<Option<Arc<ExpanderDefinition>>> {
        let Some(input) = self.expander_definition_input() else {
            return Ok(None);
        };
        input.definition(db)
    }

    pub(crate) fn expander_documentation(
        self,
        db: &QueryContext<'_>,
        description_id: ExpanderDescriptionId,
    ) -> ajika::Result<Option<String>> {
        let Some(input) = self.expander_definition_input() else {
            return Ok(None);
        };
        Ok(input
            .documentation(db)?
            .and_then(|docs| docs.get(description_id).map(str::to_owned)))
    }

    pub(crate) fn builtin_proc_macro(
        self,
        db: &QueryContext<'_>,
    ) -> ajika::Result<Option<BuiltinProcMacro>> {
        let Some(input) = self.expander_definition_input() else {
            return Ok(None);
        };
        input.builtin(db)
    }

    /// Read a built-in's input through the current query, including absent paths.
    /// A later saved input can supply a file that was missing during expansion.
    pub(crate) fn read_builtin_file(
        db: &QueryContext<'_>,
        path: &Path,
    ) -> anyhow::Result<Option<Arc<str>>> {
        let Some(file) = SourceInput::file_at(db, path)? else {
            return Ok(None);
        };
        if !SourceInput::is_readable(db, file)? {
            return Ok(None);
        }
        Ok(Some(SourceInput::entry(db, file)?.text()?))
    }

    pub(crate) fn expander_definition_input(self) -> Option<ExpanderDefinitionInput> {
        if !self.is_proc_macro() {
            return None;
        }
        let kind = match self.data.kind {
            MacroDefinitionKind::Invocation => ProcMacroKind::FunctionLike,
            MacroDefinitionKind::Attribute => ProcMacroKind::Attribute,
            MacroDefinitionKind::Derive => ProcMacroKind::Derive,
        };
        Some(ExpanderDefinitionInput::at((
            self.def_ref.origin.origin_crate().package,
            kind,
            self.local_def.name.clone(),
        )))
    }

    /// Returns the defining-crate function behind a proc-macro export.
    pub fn proc_macro_implementation(self) -> Option<LocalDefRef> {
        self.data
            .proc_macro_implementation()
            .map(|local_def| LocalDefRef {
                origin: self.def_ref.origin,
                local_def,
            })
    }

    /// Projects retained DefMap data into the syntax-only input accepted by the macro runtime.
    ///
    /// Compiler builtins have no declarative implementation to compile, so callers must handle
    /// their builtin identity before asking for this view.
    pub fn declarative_definition(self) -> Option<DeclarativeMacroDefinition<'a>> {
        if self.data.builtin.is_some() || self.is_proc_macro() {
            return None;
        }

        Some(match &self.data.payload {
            MacroDefinitionPayload::MacroRules { body } => DeclarativeMacroDefinition::MacroRules {
                dollar_crate: self.data.dollar_crate,
                body: body.as_ref(),
            },
            MacroDefinitionPayload::MacroDef { args, body } => {
                DeclarativeMacroDefinition::MacroDef {
                    dollar_crate: self.data.dollar_crate,
                    args: args.as_ref(),
                    body: body.as_ref(),
                }
            }
            MacroDefinitionPayload::ProcMacro { .. } => {
                unreachable!("proc macros return before declarative payload projection")
            }
        })
    }
}

impl PartialEq for MacroDefinitionView<'_> {
    fn eq(&self, other: &Self) -> bool {
        // Candidate uniqueness is definition identity; local data is the expansion payload.
        if self.def_ref != other.def_ref {
            return false;
        }

        // Within one DefMap snapshot, one local-def ref should always point at the same borrowed
        // records. Keep the asserts here so equality can stay focused on candidate identity.
        debug_assert_eq!(self.local_def, other.local_def);
        debug_assert_eq!(self.data, other.data);

        true
    }
}

impl Eq for MacroDefinitionView<'_> {}
