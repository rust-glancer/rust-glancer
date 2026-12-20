use std::path::Path;

use zed_extension_api as zed;

use super::{ReleaseSource, ServerVersion};

const GITHUB_REPOSITORY: &str = "rust-glancer/rust-glancer";

pub(super) struct GitHub<'a> {
    pub(super) language_server_id: &'a zed::LanguageServerId,
}

impl ReleaseSource for GitHub<'_> {
    fn lookup(&self, version: &ServerVersion) -> zed::Result<zed::GithubRelease> {
        zed::set_language_server_installation_status(
            self.language_server_id,
            &zed::LanguageServerInstallationStatus::CheckingForUpdate,
        );
        match version {
            ServerVersion::Latest => zed::latest_github_release(
                GITHUB_REPOSITORY,
                zed::GithubReleaseOptions {
                    require_assets: true,
                    pre_release: false,
                },
            )
            .map_err(|error| format!("failed to find the latest Rust Glancer release: {error}")),
            ServerVersion::Pinned(version) => {
                let tag = format!("v{version}");
                zed::github_release_by_tag_name(GITHUB_REPOSITORY, &tag)
                    .map_err(|error| format!("failed to find Rust Glancer release {tag}: {error}"))
            }
        }
    }

    fn download(
        &self,
        asset: &zed::GithubReleaseAsset,
        destination: &Path,
        executable: &str,
    ) -> zed::Result<()> {
        zed::set_language_server_installation_status(
            self.language_server_id,
            &zed::LanguageServerInstallationStatus::Downloading,
        );
        zed::download_file(
            &asset.download_url,
            destination.to_string_lossy().as_ref(),
            zed::DownloadedFileType::GzipTar,
        )
        .map_err(|error| {
            format!(
                "failed to download Rust Glancer asset {}: {error}",
                asset.name
            )
        })?;

        let downloaded_binary = destination.join(executable);
        if !downloaded_binary.is_file() {
            return Err(format!(
                "Rust Glancer asset {} did not contain {executable} at its root",
                asset.name
            ));
        }

        zed::make_file_executable(downloaded_binary.to_string_lossy().as_ref()).map_err(|error| {
            format!(
                "failed to make managed server {} executable: {error}",
                downloaded_binary.display()
            )
        })
    }
}
