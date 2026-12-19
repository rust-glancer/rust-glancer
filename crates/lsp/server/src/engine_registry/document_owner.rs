//! Resolves ownership once for the lifetime of an open editor document.
//!
//! Cargo workspace discovery is allowed when a document opens. The result is recorded in the
//! registry and reused until close, so ordinary semantic requests never need their own routing
//! heuristic or filesystem lookup. Files outside configured workspace folders fall back to the
//! active ready engine when one exists.

use std::path::{Path, PathBuf};

use anyhow::Context as _;
use rg_std::{
    NormalizedPathBuf,
    cargo::{LocateProjectError, cargo_program, locate_workspace_manifest},
};

use super::{
    routing::EngineId,
    state::{EngineRegistryInner, ReservedEngineRoute},
};

/// A document-scoped routing decision before the engine process has necessarily become ready.
#[derive(Debug)]
pub(super) struct DocumentOwner {
    route: ReservedEngineRoute,
    source: DocumentOwnerSource,
}

impl DocumentOwner {
    /// Resolves the engine that owns an opened document and remembers that route until close.
    pub(super) fn new(
        inner: &mut EngineRegistryInner,
        path: &NormalizedPathBuf,
    ) -> anyhow::Result<Option<Self>> {
        // Do we know this file? If yes, return it.
        if let Some(id) = inner.open_file_owner(path) {
            return Ok(Some(Self::cached(id)));
        }

        // Outside configured folders, files are usually dependencies or sysroot sources reached
        // from an active project, so we assume that it's a part of the same engine.
        //
        // TODO: This is not a correct approach, this is a heuristic. It can fail in some cases
        // where it shouldn't. However, it's good enough for 95% normal user flows and there
        // is a ton of other things that are missing in this project, so implementing a perfect
        // solution is not a priority for now. Additionally, implementing a _proper_ solution
        // is going to be a tradeoff anyway, e.g.:
        // - If we just open a random Rust file, do we start a new LSP for it? When do we shut
        //   it down, if so?
        // - If we open a local project that is dependency of another project in the same
        //   workspace, do we start LSP for it? What if we first open a dependency, and then
        //   "parent"?
        // Answering these questions is postponed until it _really_ becomes an issue and
        // there will be real users affected by this heuristic.
        let Some(discovery_workspace) = inner.routing.discovery_workspace_for(path).cloned() else {
            return Ok(Self::fallback(inner, path));
        };

        // Ask Cargo for the workspace root from the containing discovery root rather
        // than from the document directory. Nested rust-toolchain overrides can be older than the
        // workspace itself and break lightweight routing before analysis gets involved.
        if let Some(workspace_root) = Self::locate_workspace_root(path, &discovery_workspace)?
            && let Some(owner) = Self::for_cargo_workspace(inner, path, workspace_root)
        {
            return Ok(Some(owner));
        }

        // Cargo could not associate the opened file with a routable workspace, so keep it
        // contextual and use the last active engine if one is available.
        Ok(Self::fallback(inner, path))
    }

    /// Reuses the engine remembered when the document was opened.
    fn cached(id: EngineId) -> Self {
        Self::existing(id, DocumentOwnerSource::OpenFileCache)
    }

    /// Resolves Cargo's workspace root and reserves the workspace engine.
    fn for_cargo_workspace(
        inner: &mut EngineRegistryInner,
        path: &NormalizedPathBuf,
        workspace_root: NormalizedPathBuf,
    ) -> Option<Self> {
        let route = inner.reserve_workspace_root(workspace_root)?;
        inner.set_open_file(path.clone(), route.id());

        Some(Self {
            route,
            source: DocumentOwnerSource::CargoWorkspace,
        })
    }

    /// Falls back to the last active ready engine for files outside known workspaces.
    fn fallback(inner: &mut EngineRegistryInner, path: &NormalizedPathBuf) -> Option<Self> {
        let id = inner.active_ready_id()?;
        inner.set_open_file(path.clone(), id);

        Some(Self::existing(id, DocumentOwnerSource::ActiveFallback))
    }

    pub(super) fn id(&self) -> EngineId {
        self.route.id()
    }

    pub(super) fn source(&self) -> DocumentOwnerSource {
        self.source
    }

    pub(super) fn into_route(self) -> ReservedEngineRoute {
        self.route
    }

    fn existing(id: EngineId, source: DocumentOwnerSource) -> Self {
        Self {
            route: ReservedEngineRoute::Existing(id),
            source,
        }
    }

    pub(super) fn locate_workspace_root(
        path: &NormalizedPathBuf,
        discovery_workspace: &NormalizedPathBuf,
    ) -> anyhow::Result<Option<NormalizedPathBuf>> {
        let Some(document_dir) = path
            .as_path()
            .is_dir()
            .then(|| path.to_path_buf())
            .or_else(|| path.parent().map(NormalizedPathBuf::into_path_buf))
        else {
            return Ok(None);
        };
        let Some(manifest_path) =
            Self::nearest_manifest(&document_dir, discovery_workspace.as_path())
        else {
            return Ok(None);
        };

        tracing::debug!(cwd = %discovery_workspace.display(), manifest_path = %manifest_path.display(), "running cargo locate-project");
        let workspace_manifest = match locate_workspace_manifest(
            cargo_program().as_os_str(),
            discovery_workspace.as_path(),
            &manifest_path,
        ) {
            Ok(manifest) => manifest,
            Err(LocateProjectError::CommandFailed { status, stderr }) => {
                if !stderr.contains("could not find `Cargo.toml`") {
                    tracing::warn!(
                        cwd = %discovery_workspace.display(),
                        manifest_path = %manifest_path.display(),
                        %status,
                        %stderr,
                        "cargo locate-project failed; falling back to active engine"
                    );
                }
                return Ok(None);
            }
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "while attempting to locate Cargo workspace from {}",
                        discovery_workspace.as_path().join(&manifest_path).display()
                    )
                });
            }
        };
        let workspace_manifest =
            NormalizedPathBuf::resolve_from(discovery_workspace, workspace_manifest)?;

        let workspace_root = workspace_manifest
            .parent()
            .expect("Cargo workspace manifest path should have a parent directory");
        Ok(Some(workspace_root))
    }

    /// Find the nearest manifest and give Cargo a path relative to its working directory.
    /// On Windows the working directory can lose the `\\?\` prefix during process startup.
    /// With an absolute manifest path, Cargo can then see two different paths for the same
    /// package and fail to recognize it as a workspace member.
    fn nearest_manifest(document_dir: &Path, cwd: &Path) -> Option<PathBuf> {
        let manifest_dir = document_dir
            .ancestors()
            .find(|dir| dir.join("Cargo.toml").is_file())?;

        // Both directories are ancestors of the document. If the editor opened a folder
        // inside the package, e.g. `app/src`, we need `../Cargo.toml`.
        let mut relative: PathBuf = match manifest_dir.strip_prefix(cwd) {
            Ok(dir) => dir.to_path_buf(),
            Err(_) => cwd
                .strip_prefix(manifest_dir)
                .ok()?
                .components()
                .map(|_| "..")
                .collect(),
        };
        relative.push("Cargo.toml");
        Some(relative)
    }
}

/// Explains which rule selected a document owner, mostly for tracing and tests.
#[derive(Clone, Copy, Debug)]
pub(super) enum DocumentOwnerSource {
    OpenFileCache,
    CargoWorkspace,
    ActiveFallback,
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use rg_std::NormalizedPathBuf;
    use test_fixture::fixture_crate;

    use super::DocumentOwner;

    #[test]
    fn nearest_manifest_is_relative_to_cargos_working_directory() {
        let fixture = fixture_crate(
            r#"
//- /workspace/Cargo.toml
[workspace]
members = ["crates/app"]
resolver = "3"

//- /workspace/crates/app/Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

//- /workspace/crates/app/src/nested/module.rs
pub struct App;
"#,
        );
        let normalized = |path| {
            NormalizedPathBuf::from_absolute(fixture.path(path))
                .expect("fixture path should normalize")
        };
        let document_dir = normalized("workspace/crates/app/src/nested");
        for (folder, expected) in [
            ("workspace", "crates/app/Cargo.toml"),
            ("workspace/crates/app", "Cargo.toml"),
            ("workspace/crates/app/src/nested", "../../Cargo.toml"),
        ] {
            let manifest = DocumentOwner::nearest_manifest(
                document_dir.as_path(),
                normalized(folder).as_path(),
            )
            .expect("nested source directory should resolve its package manifest");
            assert_eq!(manifest, Path::new(expected), "opened {folder}");
        }
    }
}
