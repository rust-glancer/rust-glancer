//! Model the Rust API of `#[derive(pest_derive::Parser)]` from the caller's grammar.

mod grammar;
mod output;
#[cfg(test)]
mod tests;

use std::{
    path::Path,
    sync::{Arc, LazyLock},
};

use cargo_metadata::semver::VersionReq;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::ExpansionSyntax;
use rg_tt::{Span, TopSubtree};
use syn::DeriveInput;

use self::grammar::Grammar;
use crate::builtin::{BuiltinError, BuiltinExport, BuiltinProcMacro};

pub(crate) static PARSER_EXPORT: BuiltinExport = BuiltinExport {
    package: "pest_derive",
    name: "Parser",
    kind: ProcMacroKind::Derive,
    versions: LazyLock::new(|| {
        VersionReq::parse(">=2.9.5, <3.0.0").expect("valid Pest version requirement")
    }),
    builtin: BuiltinProcMacro::PestParser,
};

pub(super) fn expand(
    owner: &TopSubtree,
    site: Span,
    package_root: &Path,
    read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
) -> Result<ExpansionSyntax, BuiltinError> {
    let Ok(input) = syn::parse_str::<DeriveInput>(&owner.view().token_trees().to_string()) else {
        return Err(BuiltinError::Unsupported);
    };
    let grammar = Grammar::load(&input.attrs, package_root, read)?;
    grammar.expand(&input, site)
}
