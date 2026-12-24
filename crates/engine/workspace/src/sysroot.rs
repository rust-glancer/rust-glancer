//! Discovers and validates source roots for compiler-provided Rust crates.
//!
//! The LSP can continue without rust-src, so discovery returns `None` when the selected toolchain
//! has no complete source tree. A usable tree must contain every compiler-provided crate that
//! rust-glancer models.

use std::{
    env, fmt,
    path::{Path, PathBuf},
};

use rg_std::{MemorySize, cargo::RustTool};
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
    pub fn discover(workspace_root: &Path) -> Option<Self> {
        // Respect `RUST_SRC_PATH` first (used by Nix and custom toolchain layouts where
        // standard-library sources live outside `rustc --print sysroot`).
        if let Some(rust_src_path) = env::var_os("RUST_SRC_PATH")
            && !rust_src_path.is_empty()
            && let Some(sources) = Self::from_library_root(rust_src_path)
        {
            return Some(sources);
        }

        let output = RustTool::Rustc
            .command(workspace_root)
            .args(["--print", "sysroot"])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }

        let sysroot = Path::new(str::from_utf8(&output.stdout).ok()?.trim());
        if !sysroot.is_absolute() {
            return None;
        }
        let library_root = sysroot.join("lib/rustlib/src/rust/library");
        if let Some(sources) = Self::from_library_root(&library_root) {
            return Some(sources);
        }

        let mut rustup = RustTool::Rustup.command(workspace_root);
        tracing::info!(
            workspace = %workspace_root.display(),
            rustup = %Path::new(rustup.get_program()).display(),
            "installing rust-src"
        );
        let output = rustup
            .args(["component", "add", "rust-src"])
            .output()
            .inspect_err(|error| tracing::warn!(%error, "could not run rustup to install rust-src"))
            .ok()?;
        if !output.status.success() {
            tracing::warn!(
                status = %output.status,
                stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                "rustup failed to install rust-src"
            );
            return None;
        }

        // A successful rustup command alone doesn't tell us whether this rustc can
        // see the sources. For example, rustc may come from a system package.
        let sources = Self::from_library_root(&library_root);
        if sources.is_none() {
            tracing::warn!(
                path = %library_root.display(),
                "rust-src still missing or incomplete after installation"
            );
        }
        sources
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
