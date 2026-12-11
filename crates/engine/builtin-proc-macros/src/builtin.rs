use std::{
    path::Path,
    sync::{Arc, LazyLock},
};

use cargo_metadata::semver::{Version, VersionReq};
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax};
use rg_std::MemorySize;
use rg_tt::{Span, TopSubtree};
use wincode::{SchemaRead, SchemaWrite};

use super::sqlx;

/// A built-in that can supplement a selected bundled rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, MemorySize, SchemaRead, SchemaWrite)]
pub enum BuiltinProcMacro {
    SqlxQuery,
}

/// Identifies the export whose calling convention and result the built-in models.
pub(crate) struct BuiltinExport {
    pub(crate) package: &'static str,
    pub(crate) name: &'static str,
    pub(crate) kind: ProcMacroKind,
    pub(crate) versions: LazyLock<VersionReq>,
    pub(crate) builtin: BuiltinProcMacro,
}

impl BuiltinExport {
    fn matches(&self, package: &str, version: &Version, kind: ProcMacroKind, export: &str) -> bool {
        self.package == package
            && self.name == export
            && self.kind == kind
            && self.versions.matches(version)
    }
}

static EXPORTS: &[&BuiltinExport] = &[&sqlx::QUERY_EXPORT];

impl BuiltinProcMacro {
    /// Look up the implementation for an eligible export from a crates.io package.
    pub fn for_export(
        package: &str,
        version: &Version,
        kind: ProcMacroKind,
        export: &str,
    ) -> Option<Self> {
        EXPORTS
            .iter()
            .find(|entry| entry.matches(package, version, kind, export))
            .map(|entry| entry.builtin)
    }

    /// Supply generated Rust using the given project file reader.
    /// An unsupported invocation or missing project data can return `Ok(None)`.
    /// The caller keeps the rule's reads and hover notes in either case.
    pub fn expand(
        self,
        args: &TopSubtree,
        site: Span,
        position: ExpansionParseKind,
        package_root: &Path,
        workspace_root: &Path,
        read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> anyhow::Result<Option<ExpansionSyntax>> {
        match self {
            Self::SqlxQuery => {
                sqlx::expand(args, site, position, package_root, workspace_root, read)
            }
        }
    }
}
