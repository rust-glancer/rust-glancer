use std::{
    fs,
    path::{Path, PathBuf},
};

use semver::Version;
use zed_extension_api::{self as zed, serde_json};

use super::{ManagedServer, ReleaseSource, ServerPlatform, ServerVersion};

#[test]
fn maps_supported_platforms_to_release_assets_and_cache_paths() {
    let test_cases = [
        (
            zed::Os::Mac,
            zed::Architecture::Aarch64,
            "aarch64-apple-darwin",
            "rust-glancer",
        ),
        (
            zed::Os::Mac,
            zed::Architecture::X8664,
            "x86_64-apple-darwin",
            "rust-glancer",
        ),
        (
            zed::Os::Linux,
            zed::Architecture::Aarch64,
            "aarch64-unknown-linux-gnu",
            "rust-glancer",
        ),
        (
            zed::Os::Linux,
            zed::Architecture::X8664,
            "x86_64-unknown-linux-gnu",
            "rust-glancer",
        ),
        (
            zed::Os::Windows,
            zed::Architecture::Aarch64,
            "aarch64-pc-windows-msvc",
            "rust-glancer.exe",
        ),
        (
            zed::Os::Windows,
            zed::Architecture::X8664,
            "x86_64-pc-windows-msvc",
            "rust-glancer.exe",
        ),
    ];

    for (os, architecture, expected_target, expected_executable) in test_cases {
        let platform =
            ServerPlatform::from_zed(os, architecture).expect("test platform should be supported");

        let server = ManagedServer {
            platform,
            root: Path::new("servers"),
        };
        assert_eq!(platform.target, expected_target);
        assert_eq!(
            platform.asset_name(),
            format!("rust-glancer-{expected_target}.tar.gz")
        );
        assert_eq!(
            server.binary_path(&Version::new(1, 2, 3)),
            PathBuf::from("servers")
                .join("1.2.3")
                .join(expected_target)
                .join(expected_executable)
        );
    }
}

#[test]
fn only_latest_and_stable_tags_are_valid() {
    for (setting, expected) in [
        (None, Some(ServerVersion::Latest)),
        (
            Some(serde_json::json!("latest")),
            Some(ServerVersion::Latest),
        ),
        (
            Some(serde_json::json!("v0.5.3")),
            Some(ServerVersion::Pinned(Version::new(0, 5, 3))),
        ),
        (Some(serde_json::json!("manual")), None),
        (Some(serde_json::json!("v0.5.3-rc.1")), None),
        (Some(serde_json::json!("v0.5.3/../other")), None),
        (Some(serde_json::json!(true)), None),
    ] {
        assert_eq!(
            ServerVersion::from_setting(setting.as_ref()).ok(),
            expected,
            "{setting:?}"
        );
    }
}

#[test]
fn latest_reuses_recent_checks_and_keeps_pins_available_offline() {
    let temp = tempfile::tempdir().unwrap();
    let server = fixture(temp.path());
    let pin = ServerVersion::Pinned(Version::new(0, 5, 3));
    let pinned = server.resolve(&pin, &Releases::Online("v0.10.0")).unwrap();

    // Start with a server installed by an older extension. Moving from 0.9 to 0.10
    // also checks that we compare versions numerically.
    let previous = install(&server, "0.9.0");
    let older = install(&server, "0.8.0");
    let latest = server
        .resolve(&ServerVersion::Latest, &Releases::Online("v0.10.0"))
        .unwrap();

    assert_eq!(fs::read_to_string(&latest).unwrap(), "v0.10.0");
    assert!(previous.is_file());
    assert!(!older.exists());
    assert_eq!(
        server
            .resolve(&ServerVersion::Latest, &Releases::NoRequests)
            .unwrap(),
        latest
    );
    assert_eq!(server.resolve(&pin, &Releases::NoRequests).unwrap(), pinned);
    assert_eq!(fs::read_to_string(pinned).unwrap(), "v0.5.3");
}

#[test]
fn failed_updates_leave_the_newest_complete_installation_usable() {
    let temp = tempfile::tempdir().unwrap();
    let server = fixture(temp.path());
    install(&server, "0.9.0");
    let newest = install(&server, "0.10.0");
    fs::create_dir_all(temp.path().join("0.11.0").join(server.platform.target)).unwrap();

    for releases in [
        Releases::Offline,
        Releases::MissingAsset,
        Releases::Interrupted,
    ] {
        assert_eq!(
            server.resolve(&ServerVersion::Latest, &releases).unwrap(),
            newest
        );
    }

    let pin = ServerVersion::Pinned(Version::new(0, 11, 0));
    assert!(server.resolve(&pin, &Releases::Offline).is_err());
    let updated = server
        .resolve(&ServerVersion::Latest, &Releases::Online("v0.11.0"))
        .unwrap();
    assert_eq!(fs::read_to_string(updated).unwrap(), "v0.11.0");
}

#[test]
fn latest_never_downgrades_a_cached_server() {
    let temp = tempfile::tempdir().unwrap();
    let server = fixture(temp.path());
    let newest = install(&server, "0.10.0");
    let selected = server
        .resolve(&ServerVersion::Latest, &Releases::Online("v0.9.0"))
        .unwrap();
    assert_eq!(selected, newest);
}

fn fixture(root: &Path) -> ManagedServer<'_> {
    ManagedServer {
        root,
        platform: ServerPlatform::from_zed(zed::Os::Linux, zed::Architecture::X8664).unwrap(),
    }
}

fn install(server: &ManagedServer<'_>, version: &str) -> PathBuf {
    let dir = server.root.join(version).join(server.platform.target);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(server.platform.executable);
    fs::write(&path, format!("v{version}")).unwrap();
    path
}

enum Releases {
    Online(&'static str),
    Offline,
    NoRequests,
    MissingAsset,
    Interrupted,
}

impl ReleaseSource for Releases {
    fn lookup(&self, version: &ServerVersion) -> zed::Result<zed::GithubRelease> {
        let latest = match self {
            Self::Online(tag) => *tag,
            Self::Offline => return Err("offline".into()),
            Self::NoRequests => panic!("cached server should start without a lookup"),
            Self::MissingAsset | Self::Interrupted => "v0.11.0",
        };
        let tag = match version {
            ServerVersion::Latest => latest.to_owned(),
            ServerVersion::Pinned(version) => format!("v{version}"),
        };
        let asset = match self {
            Self::MissingAsset => "rust-glancer-linux-x64.vsix",
            _ => "rust-glancer-x86_64-unknown-linux-gnu.tar.gz",
        };
        Ok(zed::GithubRelease {
            version: tag.clone(),
            assets: vec![zed::GithubReleaseAsset {
                name: asset.to_owned(),
                download_url: tag,
            }],
        })
    }

    fn download(
        &self,
        asset: &zed::GithubReleaseAsset,
        destination: &Path,
        executable: &str,
    ) -> zed::Result<()> {
        fs::write(destination.join(executable), &asset.download_url).unwrap();
        if matches!(self, Self::Interrupted) {
            return Err("interrupted download".into());
        }
        Ok(())
    }
}
