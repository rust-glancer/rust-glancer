//! Rust tool lookup and Cargo workspace discovery shared by the server and analysis engine.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsString,
    path::{Path, PathBuf},
    process::Command,
};

pub use self::{
    locate_project::{LocateProjectError, locate_workspace_manifest},
    sysroot::{install_rust_src, rustc_sysroot},
};

mod locate_project;
mod sysroot;
#[cfg(test)]
mod tests;

/// Opening a project can request rust-src explicitly, but should never fetch a whole
/// toolchain just because a rust-toolchain.toml mentions it.
pub const NO_RUSTUP_AUTO_INSTALL_ENV: (&str, &str) = ("RUSTUP_AUTO_INSTALL", "0");

/// Cargo resolves a relative CARGO_HOME from the directory where we run it.
pub fn cargo_home(cwd: &Path) -> Option<PathBuf> {
    cargo_home_with_env(cwd, |key| env::var_os(key))
}

fn cargo_home_with_env(cwd: &Path, var: impl Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    let home = var("CARGO_HOME")
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            // Diagnostics can run with a different home directory than the server.
            var(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(env::home_dir)
                .map(|home| home.join(".cargo"))
        })?;
    std::path::absolute(cwd.join(home)).ok()
}

#[derive(Clone, Copy, Debug)]
pub enum RustTool {
    Cargo,
    Rustc,
    Rustfmt,
    Rustup,
}

impl RustTool {
    pub fn path(self, cwd: &Path) -> PathBuf {
        self.path_with_env(cwd, |key| env::var_os(key))
    }

    /// Honor the caller's tool override and PATH. GUI editors can start without
    /// Cargo's bin directory on PATH, so also try the rustup proxies there.
    fn path_with_env(self, cwd: &Path, var: impl Fn(&str) -> Option<OsString>) -> PathBuf {
        let (name, variable) = match self {
            Self::Cargo => ("cargo", "CARGO"),
            Self::Rustc => ("rustc", "RUSTC"),
            Self::Rustfmt => ("rustfmt", "RUSTFMT"),
            Self::Rustup => ("rustup", "RUSTUP"),
        };
        let binary = |dir: PathBuf| {
            // Keep the proxy's filename. Resolving symlinks can turn `rustc` into `rustup`.
            let path = dir.join(name).with_extension(env::consts::EXE_EXTENSION);
            let metadata = path.metadata().ok()?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;

                // A non-executable file shouldn't hide a later entry on PATH.
                if metadata.permissions().mode() & 0o111 == 0 {
                    return None;
                }
            }
            metadata.is_file().then_some(path)
        };
        let proxy = || binary(cargo_home_with_env(cwd, &var)?.join("bin"));
        let configured = || {
            var(variable)
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
        };
        let on_path = || {
            let path = env::split_paths(&var("PATH")?)
                .filter(|dir| !dir.as_os_str().is_empty())
                .filter_map(|dir| std::path::absolute(cwd.join(dir)).ok())
                .find_map(binary)?;
            // On Unix, let execvp skip entries that only other users can execute.
            Some(if cfg!(unix) {
                PathBuf::from(name)
            } else {
                path
            })
        };
        // For component installation prefer rustup itself from Cargo's bin directory.
        match self {
            Self::Rustup => proxy().or_else(configured).or_else(on_path),
            _ => configured().or_else(on_path).or_else(proxy),
        }
        .unwrap_or_else(|| PathBuf::from(name))
    }

    /// Run in the workspace so rustup can see the project's toolchain override.
    pub fn command(self, cwd: &Path) -> Command {
        self.command_with_env(cwd, &BTreeMap::new())
    }

    /// Use the same environment to find the executable and to run it. For example,
    /// a diagnostics command can have its own PATH or CARGO_HOME.
    pub fn command_with_env(self, cwd: &Path, extra_env: &BTreeMap<String, String>) -> Command {
        let path = self.path_with_env(cwd, |key| {
            // Command::envs applies the last matching entry. On Windows, Path and PATH match.
            let configured = if cfg!(windows) {
                extra_env
                    .iter()
                    .rev()
                    .find(|(name, _)| name.eq_ignore_ascii_case(key))
                    .map(|(_, value)| value)
            } else {
                extra_env.get(key)
            };
            configured.map(Into::into).or_else(|| env::var_os(key))
        });
        let mut command = Command::new(path);
        command
            .current_dir(cwd)
            .envs([NO_RUSTUP_AUTO_INSTALL_ENV])
            .envs(extra_env);
        command
    }
}
