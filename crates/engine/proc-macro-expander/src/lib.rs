//! Rust Glancer uses expander rules to understand procedural macro calls without
//! running the macros. A rule can describe the Rust that a call generates, the
//! input it uses, or both.
//!
//! A proc-macro crate can export several macros. A `.rge` file describes one of
//! them, such as the `instrument` attribute. During workspace loading,
//! [`registry::ProcExpanderRegistry`] selects an [`ExpanderDefinition`] for
//! each supported export. Once a call resolves to that macro, [`ProcExpander`]
//! matches its input against the selected rule.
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

use self::descriptions::DescriptionNames;
pub use self::{
    body::ExpanderBodySyntax,
    descriptions::{ExpanderDescriptionId, ExpanderDocumentation},
    expander::{ExpanderInput, ExpanderOutput, ProcExpander},
    reads::{ExpanderInputRead, ExpanderInputReadKind, ExpanderNote},
};

mod body;
mod descriptions;
mod expander;
mod language;
mod reads;
pub mod registry;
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
    /// Names from the bundle's `[descriptions]` table. A `note` resolves the name in
    /// the rule and keeps its ID in the expansion result.
    description_names: Arc<DescriptionNames>,
}
