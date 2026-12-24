//! Discovers and validates source roots for compiler-provided Rust crates.
//!
//! A usable tree must contain every compiler-provided crate that Rust Glancer models.
//! Callers decide whether to continue without these sources when discovery fails.

use std::{
    env, fmt, io,
    path::{Path, PathBuf},
};

use rg_std::MemorySize;
use wincode::{SchemaRead, SchemaWrite};

/// Sysroot crates that rust-glancer can model as ordinary library roots.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, MemorySize, SchemaRead, SchemaWrite,
)]
#[memsize(leaf)]
pub enum SysrootCrate {
    Core,
    Alloc,
    Std,
    ProcMacro,
}

impl SysrootCrate {
    /// Every sysroot crate that rust-glancer models from an installed rust-src component.
    pub(crate) const ALL: [Self; 4] = [Self::Core, Self::Alloc, Self::Std, Self::ProcMacro];

    pub fn name(self) -> &'static str {
        match self {
            Self::Core => "core",
            Self::Alloc => "alloc",
            Self::Std => "std",
            Self::ProcMacro => "proc_macro",
        }
    }
}

impl fmt::Display for SysrootCrate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

#[derive(Debug, derive_more::Display)]
pub enum SysrootError {
    #[display("rustc --print sysroot failed: {_0}")]
    Rustc(io::Error),
    #[display("rustup component add rust-src failed: {_0}")]
    Install(io::Error),
    #[display("rust-src is missing or incomplete at `{}` after installation", _0.display())]
    MissingSources(PathBuf),
}

impl std::error::Error for SysrootError {}

/// Validated Rust standard-library source tree.
///
/// Construction requires source roots for every crate represented by [`SysrootCrate`]. This
/// matches the complete `library` tree installed by the standard rust-src component.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize)]
pub struct SysrootSources {
    pub(crate) library_root: PathBuf,
}

impl SysrootSources {
    /// Discovers rust-src using `RUST_SRC_PATH` or the toolchain selected for `workspace_root`.
    ///
    /// If the selected toolchain lacks the sources, wait for one attempt to install rust-src.
    /// The LSP can still open the workspace when rustup is unavailable or the download fails.
    pub fn discover(workspace_root: &Path) -> Result<Self, SysrootError> {
        // Respect `RUST_SRC_PATH` first (used by Nix and custom toolchain layouts where
        // standard-library sources live outside `rustc --print sysroot`).
        if let Some(rust_src_path) = env::var_os("RUST_SRC_PATH")
            && !rust_src_path.is_empty()
            && let Some(sources) = Self::from_library_root(rust_src_path)
        {
            return Ok(sources);
        }

        let sysroot = rg_toolchain::rustc_sysroot(workspace_root).map_err(SysrootError::Rustc)?;
        let library_root = sysroot.join("lib/rustlib/src/rust/library");
        if let Some(sources) = Self::from_library_root(&library_root) {
            return Ok(sources);
        }

        tracing::info!(workspace = %workspace_root.display(), "installing rust-src");
        rg_toolchain::install_rust_src(workspace_root).map_err(SysrootError::Install)?;

        // Even when rustup succeeds, the selected rustc can come from a system package
        // and look for sources in a different directory.
        Self::from_library_root(&library_root).ok_or(SysrootError::MissingSources(library_root))
    }

    /// Builds a sysroot source model from an explicit `.../rust/library` path.
    pub fn from_library_root(library_root: impl AsRef<Path>) -> Option<Self> {
        let library_root = library_root.as_ref().canonicalize().ok()?;
        let sources = Self { library_root };

        SysrootCrate::ALL
            .iter()
            .all(|krate| sources.crate_root(*krate).is_file())
            .then_some(sources)
    }

    pub fn library_root(&self) -> &Path {
        &self.library_root
    }

    pub(crate) fn crate_root(&self, krate: SysrootCrate) -> PathBuf {
        self.library_root
            .join(krate.name())
            .join("src")
            .join("lib.rs")
    }
}
