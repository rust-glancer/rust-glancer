//! Runtime support for expanding resolved Rust macros.
//!
//! `rg_macro_expand` owns the low-level matcher/transcriber engine. This crate wraps that engine
//! in project-level runtime services: compiling stored macro definitions, caching repeated calls,
//! preparing self-contained expansion work, and running that work through a dedicated executor.
//! Callers still decide which macro is visible and how generated syntax is lowered into their IR.
//!
//! For a procedural macro with a registry rule, the runtime keeps a compiled
//! [`ProcExpander`](rg_proc_macro_expander::ProcExpander) for the resolved export.
//! Each invocation applies it to the caller's tokens, which carry their own source locations.

pub use rg_macro_expand::{
    CfgSelect, ExpansionOrigin, ExpansionParseKind, ExpansionSyntax, expander_limits,
};

pub use self::{
    cache::{MacroCompileRecord, MacroExpandRecord},
    runtime::{
        CompletedMacroExpansion, DeclarativeMacroDefinition, MacroExpansionRequest,
        MacroExpansionRuntime, PendingMacroExpansion, PreparedMacroExpansion,
        PreparedMacroExpansionResult, SharedMacroExpansionRuntime,
    },
};

mod cache;
mod executor;
mod runtime;
