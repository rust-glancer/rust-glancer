//! Rust Glancer uses expander rules to understand procedural macro calls without
//! running the macros. A rule can describe the Rust that a call generates, the
//! input it uses, or both.
//!
//! For example, consider this rule for `#[instrument(skip(request))]` on a function.
//!
//! ```text
//! macro_rules! instrument {
//!     attr(skip($p:ident)) ($f:item) => { $f } reads { parameter($p); };
//! }
//! ```
//!
//! The output `$f` keeps the function as written. The `reads` clause tells the
//! editor that `request` inside the attribute names a parameter of that function.

use std::sync::Arc;

use rg_ir_model::ProcMacroKind;
use rg_std::MemorySize;
use rg_text::{Name, RustEdition};
use wincode::{SchemaRead, SchemaWrite};

pub use self::{
    expander::{ExpanderInput, ExpanderOutput, ProcExpander},
    reads::{ExpanderNote, ReadRole, ReadRoleKind},
};

mod expander;
mod language;
mod reads;
mod structured;
mod tokens;

/// The source of a rule for one macro export, together with the information needed
/// to compile it. The registry reads this from a bundle. The macro runtime can
/// then compile a [`ProcExpander`] and reuse it across calls to that export.
#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize)]
pub struct ExpanderDefinition {
    pub export: Name,
    pub kind: ProcMacroKind,
    /// Rust edition used to read tokens written in the rule file.
    pub edition: RustEdition,
    pub rules: String,
    /// Names from the bundle's `[descriptions]` table. A `note` refers to a name
    /// in the rule and keeps its index in the expansion result.
    pub description_names: Arc<Vec<String>>,
}
