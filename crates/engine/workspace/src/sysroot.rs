//! Discovers and validates source roots for compiler-provided Rust crates.
//!
//! The LSP can continue without rust-src, so discovery returns `None` when the selected toolchain
//! has no complete source tree. A usable tree must contain every compiler-provided crate that
//! rust-glancer models.

use std::{
    env,
    ffi::OsStr,
    fmt,
    path::{Path, PathBuf},
};

use rg_std::{MemorySize, cargo::toolchain_command};
use wincode::{SchemaRead, SchemaWrite};

use crate::cargo::cargo_home;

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
        Self::discover_with(
            env::var_os("RUST_SRC_PATH").as_deref(),
            || {
                let output = toolchain_command("rustc", workspace_root)
                    .args(["--print", "sysroot"])
                    .output()
                    .ok()?;
                if !output.status.success() {
                    return None;
                }

                let sysroot = String::from_utf8(output.stdout).ok()?;
                let sysroot = PathBuf::from(sysroot.trim());
                sysroot.is_absolute().then_some(sysroot)
            },
            || Self::install_rust_src(workspace_root),
        )
    }

    pub(crate) fn discover_with(
        rust_src_path: Option<&OsStr>,
        rustc_sysroot: impl FnOnce() -> Option<PathBuf>,
        install_rust_src: impl FnOnce() -> bool,
    ) -> Option<Self> {
        // Respect `RUST_SRC_PATH` first (used by Nix and custom toolchain layouts where
        // standard-library sources live outside `rustc --print sysroot`).
        if let Some(rust_src_path) = rust_src_path
            && !rust_src_path.is_empty()
            && let Some(sources) = Self::from_library_root(rust_src_path)
        {
            return Some(sources);
        }

        let library_root = rustc_sysroot()?.join("lib/rustlib/src/rust/library");
        if let Some(sources) = Self::from_library_root(&library_root) {
            return Some(sources);
        }

        // A successful rustup command alone doesn't tell us whether this rustc can
        // see the sources. For example, rustc may come from a system package.
        if !install_rust_src() {
            return None;
        }
        let sources = Self::from_library_root(&library_root);
        if sources.is_none() {
            tracing::warn!(
                path = %library_root.display(),
                "rust-src still missing or incomplete after installation"
            );
        }
        sources
    }

    fn install_rust_src(workspace_root: &Path) -> bool {
        // Prefer rustup in Cargo's bin directory, which a GUI editor may lack on PATH.
        let rustup = cargo_home(workspace_root)
            .map(|home| {
                home.join("bin/rustup")
                    .with_extension(env::consts::EXE_EXTENSION)
            })
            .filter(|path| path.is_file())
            .or_else(|| env::var_os("RUSTUP").map(PathBuf::from))
            .unwrap_or_else(|| PathBuf::from("rustup"));

        tracing::info!(
            workspace = %workspace_root.display(),
            rustup = %rustup.display(),
            "installing rust-src"
        );
        match toolchain_command(rustup, workspace_root)
            .args(["component", "add", "rust-src"])
            .output()
        {
            Ok(output) if output.status.success() => true,
            Ok(output) => {
                tracing::warn!(
                    status = %output.status,
                    stderr = %String::from_utf8_lossy(&output.stderr).trim(),
                    "rustup failed to install rust-src"
                );
                false
            }
            Err(error) => {
                tracing::warn!(%error, "could not run rustup to install rust-src");
                false
            }
        }
    }

    /// Builds a sysroot source model from an explicit `.../rust/library` path.
    ///
    /// This is mostly used by tests, where a tiny fake sysroot is easier and more deterministic
    /// than relying on the developer's installed toolchain.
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
