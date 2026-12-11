//! Model the anonymous record produced by a checked SQLite `query!`.
//!
//! The public macro forwards to `expand_query!(source = "...", ...)`. Its
//! offline description supplies the field types and nullability. When that
//! description is missing or unsupported, the bundled rule still handles the
//! written arguments.

mod input;
mod metadata;
mod output;
#[cfg(test)]
mod tests;

use std::{
    path::Path,
    sync::{Arc, LazyLock},
};

use cargo_metadata::semver::VersionReq;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax, expander_limits::within_limits};
use rg_tt::{Span, TopSubtree};

use self::{input::Query, metadata::SqliteDescription};
use crate::builtin::{BuiltinExport, BuiltinProcMacro};

pub(crate) static QUERY_EXPORT: BuiltinExport = BuiltinExport {
    package: "sqlx-macros",
    name: "expand_query",
    kind: ProcMacroKind::FunctionLike,
    // The bundled rule can apply to later releases. This built-in also
    // depends on SQLx's offline description format and query API.
    versions: LazyLock::new(|| {
        VersionReq::parse(">=0.8.0, <0.10.0").expect("valid SQLx version requirement")
    }),
    builtin: BuiltinProcMacro::SqlxQuery,
};

pub(super) fn expand(
    args: &TopSubtree,
    site: Span,
    position: ExpansionParseKind,
    package_root: &Path,
    workspace_root: &Path,
    read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
) -> anyhow::Result<Option<ExpansionSyntax>> {
    if !matches!(
        position,
        ExpansionParseKind::Expr | ExpansionParseKind::Statements
    ) || !within_limits(args)
    {
        return Ok(None);
    }
    let Some(query) = Query::parse(args) else {
        return Ok(None);
    };
    let Some(description) = SqliteDescription::load(&query, package_root, workspace_root, read)?
    else {
        return Ok(None);
    };
    Ok(description.expand(site, position))
}
