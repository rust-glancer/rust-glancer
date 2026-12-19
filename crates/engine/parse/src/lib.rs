//! Rust syntax, source coordinates, and module-file rules.
//!
//! Saved text belongs to `rg_source`; parsing borrows that capture for one operation.
//! Callers supply the edition for their crate interpretation. This crate owns neither
//! workspace metadata nor the mapping from physical files to crates.

mod file;
mod fs;
mod line_index;
mod module;
mod query;
mod source_reader;
mod text_range_map;

pub use self::{
    file::{
        is_documentation_token, is_test_attribute, lexical_token_kind_at, parse_source_file,
        syntax_edition,
    },
    fs::resolve_path_literal,
    line_index::{LineColumnSpan, LineEndings, LineIndex, Position},
    module::{
        ModuleFileContext, ModuleFileResolution, enclosing_inline_module_path, module_path_override,
    },
    query::source_syntax,
    source_reader::SourceReader,
    text_range_map::{TextRangeMap, TextRangeMapping},
};
