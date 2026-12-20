//! Managed Rust Glancer installation for Zed.
//!
//! Different worktrees can request different versions. They share the same installation
//! directory for each version and platform, including when one of them follows "latest".

use std::{
    fs,
    path::{Path, PathBuf},
    time::Duration,
};

use semver::Version;
use zed_extension_api::{self as zed, serde_json::Value};

mod github;
#[cfg(test)]
mod tests;

pub(crate) const SERVER_BINARY: &str = "rust-glancer";

const UPDATE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const PINNED_MARKER: &str = "pinned";
const LAST_CHECKED_MARKER: &str = "last-checked";

#[derive(Debug, PartialEq, Eq)]
enum ServerVersion {
    Latest,
    Pinned(Version),
}

impl ServerVersion {
    fn from_setting(setting: Option<&Value>) -> zed::Result<Self> {
        if setting.is_none_or(|value| value == "latest") {
            return Ok(Self::Latest);
        }
        setting
            .and_then(Value::as_str)
            .and_then(Self::parse_tag)
            .map(Self::Pinned)
            .ok_or_else(|| {
                "lsp.rust-glancer.settings.server_version must be \"latest\" or a release tag \
                 like \"v0.5.3\""
                    .to_owned()
            })
    }

    fn parse_tag(tag: &str) -> Option<Version> {
        Self::parse_version(tag.strip_prefix('v')?)
    }

    // Only stable versions can name a cache directory. Check both settings and GitHub
    // responses before using a version as part of a path.
    fn parse_version(number: &str) -> Option<Version> {
        let version = Version::parse(number).ok()?;
        (version.pre.is_empty() && version.build.is_empty()).then_some(version)
    }
}

pub(crate) struct ManagedServer<'a> {
    root: &'a Path,
    platform: ServerPlatform,
}

impl ManagedServer<'_> {
    pub(crate) fn ensure_installed(
        language_server_id: &zed::LanguageServerId,
        setting: Option<&Value>,
    ) -> zed::Result<String> {
        let result = ServerVersion::from_setting(setting).and_then(|version| {
            let server = Self {
                root: Path::new("servers"),
                platform: ServerPlatform::current()?,
            };
            server.resolve(&version, &github::GitHub { language_server_id })
        });
        let status = match &result {
            Ok(_) => zed::LanguageServerInstallationStatus::None,
            Err(error) => zed::LanguageServerInstallationStatus::Failed(error.clone()),
        };
        zed::set_language_server_installation_status(language_server_id, &status);
        result.map(|path| path.to_string_lossy().into_owned())
    }

    /// A pin is an exact request. Only "latest" can fall back to a different version.
    fn resolve(
        &self,
        requested: &ServerVersion,
        releases: &impl ReleaseSource,
    ) -> zed::Result<PathBuf> {
        if let ServerVersion::Pinned(version) = requested {
            let path = self.binary_path(version);
            if !path.is_file() {
                let release = releases.lookup(requested)?;
                self.install(version, &release, releases)?;
            }

            // Another worktree following "latest" must leave this version available offline.
            let pin = self.install_dir(version).join(PINNED_MARKER);
            if !pin.exists() {
                let _ = fs::write(pin, []);
            }
            return Ok(path);
        }

        // Include servers installed by earlier versions of the extension. A partial download
        // may leave a version directory behind, so check for the executable as well.
        let mut installed = Vec::new();
        if let Ok(entries) = fs::read_dir(self.root) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if let Some(version) = name.to_str().and_then(ServerVersion::parse_version)
                    && self.binary_path(&version).is_file()
                {
                    installed.push(version);
                }
            }
        }
        installed.sort_unstable_by(|a, b| b.cmp(a));

        let newest = installed.first();
        if let Some(version) = newest
            && let Ok(checked) = fs::metadata(self.install_dir(version).join(LAST_CHECKED_MARKER))
            && let Ok(modified) = checked.modified()
            && modified
                .elapsed()
                .is_ok_and(|elapsed| elapsed < UPDATE_INTERVAL)
        {
            return Ok(self.binary_path(version));
        }

        let version = match self.update(newest, releases) {
            Ok(version) => version,
            Err(error) => {
                let Some(cached) = newest else {
                    return Err(error);
                };
                eprintln!("Rust Glancer update failed, using v{cached}: {error}");
                return Ok(self.binary_path(cached));
            }
        };

        // Cache successful checks across worktrees and Zed restarts. Failed downloads can
        // be retried on the next start, e.g. if GitHub was still receiving the release assets.
        let _ = fs::write(self.install_dir(&version).join(LAST_CHECKED_MARKER), []);

        // Keep the previous version for rollback. Cleanup is best effort, as Windows can
        // still have an older executable open in another worktree.
        for old in installed.into_iter().filter(|old| old < &version).skip(1) {
            let dir = self.install_dir(&old);
            if !dir.join(PINNED_MARKER).exists() {
                let _ = fs::remove_dir_all(dir);
                let _ = fs::remove_dir(self.root.join(old.to_string()));
            }
        }

        Ok(self.binary_path(&version))
    }

    /// GitHub may still report the previous release while a new one is being published.
    fn update(
        &self,
        newest: Option<&Version>,
        releases: &impl ReleaseSource,
    ) -> zed::Result<Version> {
        let release = releases.lookup(&ServerVersion::Latest)?;
        let version = ServerVersion::parse_tag(&release.version)
            .ok_or_else(|| format!("unexpected Rust Glancer release tag {}", release.version))?;
        if let Some(cached) = newest
            && cached >= &version
        {
            return Ok(cached.clone());
        }

        self.install(&version, &release, releases)?;
        Ok(version)
    }

    fn install_dir(&self, version: &Version) -> PathBuf {
        self.root
            .join(version.to_string())
            .join(self.platform.target)
    }

    fn binary_path(&self, version: &Version) -> PathBuf {
        self.install_dir(version).join(self.platform.executable)
    }

    /// Unpack away from the final path so an interrupted download never looks installed.
    fn install(
        &self,
        version: &Version,
        release: &zed::GithubRelease,
        releases: &impl ReleaseSource,
    ) -> zed::Result<()> {
        let asset_name = self.platform.asset_name();
        let asset = release
            .assets
            .iter()
            .find(|asset| asset.name == asset_name)
            .ok_or_else(|| {
                format!("Rust Glancer release v{version} does not contain asset {asset_name}")
            })?;

        // Another worktree may have finished installing this release during the lookup.
        if self.binary_path(version).is_file() {
            return Ok(());
        }

        // Even if an interrupted download left an executable in staging, it may be incomplete.
        let install_dir = self.install_dir(version);
        let staging_dir = install_dir.with_extension("partial");
        for dir in [&staging_dir, &install_dir] {
            if dir.exists() {
                fs::remove_dir_all(dir)
                    .map_err(|error| format!("failed to remove {}: {error}", dir.display()))?;
            }
        }
        fs::create_dir_all(&staging_dir)
            .map_err(|error| format!("failed to create {}: {error}", staging_dir.display()))?;

        let result = releases
            .download(asset, &staging_dir, self.platform.executable)
            .and_then(|()| {
                fs::rename(&staging_dir, &install_dir).map_err(|error| {
                    format!(
                        "failed to install Rust Glancer at {}: {error}",
                        install_dir.display()
                    )
                })
            });
        if result.is_err() {
            let _ = fs::remove_dir_all(staging_dir);
        }
        result
    }
}

trait ReleaseSource {
    fn lookup(&self, version: &ServerVersion) -> zed::Result<zed::GithubRelease>;
    fn download(
        &self,
        asset: &zed::GithubReleaseAsset,
        destination: &Path,
        executable: &str,
    ) -> zed::Result<()>;
}

/// Turns one supported Zed host platform into a Rust release target.
///
/// The target string feeds both the release asset name and the cache path. The executable name is
/// kept beside it because Windows archives contain `rust-glancer.exe`, while Unix archives contain
/// `rust-glancer`. Keeping both choices here prevents the downloaded asset and extracted path from
/// describing different platforms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct ServerPlatform {
    target: &'static str,
    executable: &'static str,
}

impl ServerPlatform {
    fn current() -> zed::Result<Self> {
        let (os, architecture) = zed::current_platform();
        Self::from_zed(os, architecture)
    }

    fn from_zed(os: zed::Os, architecture: zed::Architecture) -> zed::Result<Self> {
        let (target, executable) = match (os, architecture) {
            (zed::Os::Mac, zed::Architecture::Aarch64) => ("aarch64-apple-darwin", "rust-glancer"),
            (zed::Os::Mac, zed::Architecture::X8664) => ("x86_64-apple-darwin", "rust-glancer"),
            (zed::Os::Linux, zed::Architecture::Aarch64) => {
                ("aarch64-unknown-linux-gnu", "rust-glancer")
            }
            (zed::Os::Linux, zed::Architecture::X8664) => {
                ("x86_64-unknown-linux-gnu", "rust-glancer")
            }
            (zed::Os::Windows, zed::Architecture::Aarch64) => {
                ("aarch64-pc-windows-msvc", "rust-glancer.exe")
            }
            (zed::Os::Windows, zed::Architecture::X8664) => {
                ("x86_64-pc-windows-msvc", "rust-glancer.exe")
            }
            _ => {
                return Err(format!(
                    "managed Rust Glancer binaries are unavailable for {os:?}/{architecture:?}, \
                     set lsp.rust-glancer.binary.path to a local installation"
                ));
            }
        };

        Ok(Self { target, executable })
    }

    fn asset_name(self) -> String {
        format!("rust-glancer-{}.tar.gz", self.target)
    }
}
