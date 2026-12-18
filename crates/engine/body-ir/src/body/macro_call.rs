use rg_ir_model::{ExprId, LocalDefRef, SourceId};
use rg_std::{MemorySize, Shrink};
use wincode::{SchemaRead, SchemaWrite};

/// Macro information for a body. Most bodies do not need this table.
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub(crate) struct BodyMacros {
    pub(crate) calls: Vec<BodyMacroCallData>,
    /// Roots to infer for editor queries. For example, `#[instrument(fields(value = value.len()))]`
    /// can resolve `len` while keeping the written function body intact.
    pub(crate) reads: Vec<ExprId>,
}

/// Resolved macro invocation written inside a body.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct BodyMacroCallData {
    /// Whole macro call source, e.g. `format!("{}", value)`.
    pub source: SourceId,
    /// Invoked macro name occurrence used by cursor queries, e.g. `format`.
    pub name_location: SourceId,
    /// Macro definition selected by the same lookup policy used for body expansion.
    pub definition: LocalDefRef,
}
