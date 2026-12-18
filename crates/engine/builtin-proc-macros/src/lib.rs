//! Built-in analysis for selected proc-macro exports.
//!
//! Some macros need data from the calling project to describe their result.
//! For example, a SQLx query can get its row fields from a file in `.sqlx`.
//! The registry chooses when a built-in is eligible. Analysis supplies the
//! calling package and reads files through its input view. The built-in turns
//! the macro arguments and project data into Rust tokens for analysis.

pub use self::builtin::{BuiltinError, BuiltinProcMacro};

mod builtin;
mod pest;
mod sqlx;
