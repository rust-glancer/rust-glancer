//! Best-effort lockfile protection for `cargo metadata`.
//!
//! When `cargo metadata` resolves dependencies, it can update `Cargo.lock`. The file watcher can
//! see that write and trigger another workspace reload. We give Cargo a temporary copy so any
//! lockfile updates from metadata land there.
//!
//! If we can't prepare the copy, we run metadata as usual. Cargo may update the project's lockfile
//! in that case, and analysis can still proceed.

use std::{
    env,
    ffi::OsStr,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
    process::Command,
};

use cargo_metadata::{MetadataCommand, semver::Version};
use rg_std::cargo::locate_workspace_manifest;
use tempfile::TempDir;

pub(crate) const LOCKFILE_NAME: &str = "Cargo.lock";
const LOCKFILE_PATH_ENV: &str = "CARGO_RESOLVER_LOCKFILE_PATH";

/// Carries the original lockfile path and keeps its temporary copy alive while Cargo runs.
#[derive(Default)]
pub(crate) struct CargoMetadataLockfile {
    pub(crate) configured_path: Option<PathBuf>,
    _copy: Option<TempDir>,
}

impl CargoMetadataLockfile {
    pub(crate) fn prepare(
        command: &mut MetadataCommand,
        manifest_dir: &Path,
        workspace_root: Option<&Path>,
    ) -> Self {
        let metadata = command.cargo_command();
        let cargo = metadata.get_program();
        let Ok(configured_path) = Self::check_cargo_version(cargo, manifest_dir)
            .and_then(|()| Self::configured_path(manifest_dir))
            .inspect_err(Self::log_isolation_error)
        else {
            return Self::default();
        };

        let source = match &configured_path {
            Some(path) => Ok(path.clone()),
            None => Self::workspace_lockfile(cargo, manifest_dir, workspace_root),
        };
        let copy = source
            .and_then(|source| Self::copy(&source))
            .inspect_err(Self::log_isolation_error)
            .ok();
        if let Some(copy) = &copy {
            command.env(LOCKFILE_PATH_ENV, copy.path().join(LOCKFILE_NAME));
        }
        Self {
            configured_path,
            _copy: copy,
        }
    }

    fn log_isolation_error(error: &io::Error) {
        tracing::debug!(%error, "could not isolate the lockfile for Cargo metadata");
    }

    fn check_cargo_version(cargo: &OsStr, manifest_dir: &Path) -> io::Result<()> {
        let output = Command::new(cargo)
            .current_dir(manifest_dir)
            .arg("--version")
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other(format!(
                "cargo --version failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        let version = String::from_utf8_lossy(&output.stdout);
        let version = version
            .strip_prefix("cargo ")
            .and_then(|version| version.split_whitespace().next())
            .and_then(|version| Version::parse(version).ok())
            .ok_or_else(|| io::Error::other("unrecognized Cargo version"))?;
        if version < Version::new(1, 97, 0) {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Cargo lockfile redirection requires Cargo 1.97 or later",
            ));
        }
        Ok(())
    }

    fn copy(source: &Path) -> io::Result<TempDir> {
        let directory = tempfile::Builder::new()
            .prefix("rust-glancer-cargo-")
            .tempdir()?;
        let destination = directory.path().join(LOCKFILE_NAME);
        Self::validate_path(&destination)?;

        match File::open(source) {
            Ok(mut source) => {
                // Cargo writes its lockfile in place under an exclusive lock. Copy through a
                // shared lock so a concurrent Cargo command cannot leave us a partial file.
                source.lock_shared()?;
                io::copy(&mut source, &mut File::create(&destination)?)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }

        Ok(directory)
    }

    fn workspace_lockfile(
        cargo: &OsStr,
        manifest_dir: &Path,
        workspace_root: Option<&Path>,
    ) -> io::Result<PathBuf> {
        if let Some(root) = workspace_root {
            return Ok(root.join(LOCKFILE_NAME));
        }
        let manifest = locate_workspace_manifest(cargo, manifest_dir, Path::new("Cargo.toml"))
            .map_err(io::Error::other)?;
        Ok(manifest_dir.join(manifest).with_file_name(LOCKFILE_NAME))
    }

    fn configured_path(manifest_dir: &Path) -> io::Result<Option<PathBuf>> {
        #[cfg(unix)]
        let current_dir = manifest_dir.canonicalize()?;
        #[cfg(not(unix))]
        let current_dir = std::path::absolute(manifest_dir)?;

        let configured_path = match env::var_os(LOCKFILE_PATH_ENV) {
            Some(path) => Some(current_dir.join(path)),
            None => Self::config_file_path(&current_dir)?,
        };
        if let Some(path) = &configured_path {
            Self::validate_path(path)?;
        }
        Ok(configured_path)
    }

    fn config_file_path(current_dir: &Path) -> io::Result<Option<PathBuf>> {
        let cargo_home = env::var_os("CARGO_HOME")
            .filter(|path| !path.is_empty())
            .map(|path| current_dir.join(path))
            .or_else(|| env::home_dir().map(|home| home.join(".cargo")));

        // Cargo gives the closest configuration priority and prefers `config` over `config.toml`.
        for directory in current_dir
            .ancestors()
            .map(|path| path.join(".cargo"))
            .chain(cargo_home)
        {
            for name in ["config", "config.toml"] {
                let path = directory.join(name);
                let contents = match fs::read_to_string(&path) {
                    Ok(contents) => contents,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                let config = toml_edit::Document::parse(contents)
                    .map_err(|_| io::Error::other(format!("could not parse {}", path.display())))?;
                if let Some(lockfile) = config
                    .get("resolver")
                    .and_then(toml_edit::Item::as_table_like)
                    .and_then(|resolver| resolver.get("lockfile-path"))
                {
                    let lockfile = lockfile.as_str().ok_or_else(|| {
                        io::Error::other("resolver.lockfile-path must be a string")
                    })?;
                    // Cargo resolves paths from two levels above the config file.
                    let base = directory.parent().ok_or_else(|| {
                        io::Error::other("missing base directory for resolver.lockfile-path")
                    })?;
                    return Ok(Some(base.join(lockfile)));
                }
                if config.contains_key("include") {
                    return Err(io::Error::other(format!(
                        "an included Cargo config may set resolver.lockfile-path in {}",
                        path.display()
                    )));
                }
                break;
            }
        }
        Ok(None)
    }

    fn validate_path(path: &Path) -> io::Result<()> {
        // Cargo expands braces in this setting and requires the name `Cargo.lock`.
        if !path.is_absolute()
            || path.file_name() != Some(OsStr::new(LOCKFILE_NAME))
            || !path.to_str().is_some_and(|path| !path.contains(['{', '}']))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported Cargo lockfile path",
            ));
        }
        Ok(())
    }
}
