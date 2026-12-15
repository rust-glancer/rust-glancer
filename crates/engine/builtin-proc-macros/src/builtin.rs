use std::{
    path::Path,
    sync::{Arc, LazyLock},
};

use cargo_metadata::semver::{Version, VersionReq};
use proc_macro2::TokenStream;
use rg_ir_model::ProcMacroKind;
use rg_std::MemorySize;
use wincode::{SchemaRead, SchemaWrite};

use super::{pest, sqlx};

/// An optional file can be absent in a perfectly valid project. Keep that
/// separate from an unsupported input and from a failed project query.
#[derive(Debug)]
pub enum BuiltinError {
    MissingInput,
    Unsupported,
    LimitReached,
    Read(anyhow::Error),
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

static EXPORTS: &[&BuiltinExport] = &[&sqlx::QUERY_EXPORT, &pest::PARSER_EXPORT];

/// A built-in that can supplement a selected bundled rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, MemorySize, SchemaRead, SchemaWrite)]
pub enum BuiltinProcMacro {
    SqlxQuery,
    PestParser,
}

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
    /// The caller keeps the rule's reads and hover notes even without a result.
    pub fn expand_body(
        self,
        args: &str,
        package_root: &Path,
        workspace_root: &Path,
        read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> Result<TokenStream, BuiltinError> {
        match self {
            Self::SqlxQuery => sqlx::expand(args, package_root, workspace_root, read),
            Self::PestParser => Err(BuiltinError::Unsupported),
        }
    }

    /// Supply declarations for a derive, keeping the registry rule's editor input notes.
    pub fn expand_derive(
        self,
        owner: &str,
        package_root: &Path,
        read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> Result<TokenStream, BuiltinError> {
        match self {
            Self::PestParser => pest::expand(owner, package_root, read),
            Self::SqlxQuery => Err(BuiltinError::Unsupported),
        }
    }
}
