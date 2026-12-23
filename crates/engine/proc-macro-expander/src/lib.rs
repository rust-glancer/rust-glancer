//! Rust Glancer uses expander rules to understand procedural macro calls without
//! running the macros. A rule can describe the Rust a call generates, the type it
//! produces, or the input it uses.
//!
//! A proc-macro crate can export several macros. A `.rge` file can describe one
//! export or a family with the same behavior. During workspace loading,
//! [`registry::ProcExpanderRegistry`] selects an [`ExpanderDefinition`] for
//! each supported export. Once a call resolves to that macro, [`ProcExpander`]
//! matches its input against the selected rule.
//!
//! For example, consider this rule for `#[instrument(skip(request))]` on a function.
//!
//! ```text
//! macro_rules! instrument {
//!     attr(skip($p:ident)) ($f:item) => keep reads { parameter($p); };
//! }
//! ```
//!
//! The result `keep` preserves the function as written. The `reads` clause tells the
//! editor that `request` inside the attribute names a parameter of that function.
//!
//! A function-like rule can tell the editor the result type even when the actual
//! code depends on input the editor cannot interpret. For example, a SQL rule can
//! give the call a type and attach help to the query string.
//!
//! ```text
//! macro_rules! raw_sql {
//!     (Sqlite, $sql:literal) => opaque(::sea_orm::Statement)
//!         reads { note($sql, raw_sql); };
//! }
//! ```
//!
//! Even an unannotated `let statement = raw_sql!(...);` then gets the type
//! `Statement`. With `opaque(_)`, the surrounding Rust supplies the type through
//! inference. The keyword belongs to the rule result. A template such as
//! `{ opaque() }` emits an ordinary Rust function call.
//!
//! Some macros choose a path using the caller's dependencies. In a template,
//! `${crate_path(api, ::facade::api)}` looks for the Rust name `api`, then
//! `facade`. To follow Cargo renames, use
//! `${package_path("my-api", "my-facade"::api)}`. A caller that imports
//! `my-facade` as `tools` gets `tools::api` when it has no direct `my-api`.
//! If no alternative matches, the first spelling is used, with dashes
//! converted to underscores. A rule can still match an explicit path
//! supplied by the user and use the lookup only in its default branch.

use std::sync::Arc;

use rg_ir_model::ProcMacroKind;
use rg_std::MemorySize;
use rg_text::{Name, RustEdition};
use wincode::{SchemaRead, SchemaWrite};

use self::descriptions::DescriptionNames;
pub use self::{
    body::ExpanderBodySyntax,
    descriptions::{ExpanderDescriptionId, ExpanderDocumentation},
    expander::{
        AttributeEffect, ExpanderContext, ExpanderDependencies, ExpanderFailure, ExpanderInput,
        ExpanderOutput, ExpanderResult, ProcExpander,
    },
    reads::{ExpanderInputRead, ExpanderInputReadKind, ExpanderNote},
};

mod body;
pub mod builtin;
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
    pub rules: Arc<String>,
    /// Names from the bundle's `[descriptions]` table. A `note` resolves the name in
    /// the rule and keeps its ID in the expansion result.
    description_names: Arc<DescriptionNames>,
}
