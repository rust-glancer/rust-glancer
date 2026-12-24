//! Multi-engine lifecycle and routing owned by the LSP server.
//!
//! The registry is where a raw editor path is associated with one engine process. Opening a
//! document freezes that engine and its project-source identity in `OpenDocumentRoute`; later
//! requests reuse the session route instead of rediscovering ownership from the filesystem.
//! Filesystem changes go to the engine that owns the Cargo root or to the engines
//! that observed an additional file while running analysis.

use std::{
    collections::BTreeMap,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::{Arc, Weak},
};

use anyhow::Context as _;
use rg_lsp_proto::{
    CapturedSourceInput, EngineConfig, SavedProjectChanges, SysrootIssue, is_rust_or_cargo_file,
};
use rg_std::{NormalizedPathBuf, UniqueVec};
use tokio::sync::{Mutex, mpsc};
use tower_lsp_server::{Client as LspClient, gen_lsp_types::MessageType};

use crate::{
    client_status::{ClientStatusCapabilities, ClientStatusPublisher},
    config::ServerConfig,
    engine_client::{EngineClient, EngineProjectStatus, EngineProjectUpdate},
    engine_process::{EngineProcess, EngineProcessExit, EngineProcessExitMonitor},
    ingress::EditorStateHandle,
    notifications::NotificationsPublisher,
    project_watcher::FileDependencies,
};

mod document_owner;
pub(crate) mod routing;
mod slot;
mod state;

use self::{
    document_owner::DocumentOwner,
    routing::EngineId,
    slot::{EngineEntry, EngineSlot},
    state::{EngineRegistryInner, ReservedEngineRoute, ReservedEngineStart},
};

/// Routes LSP requests to the engine process that owns the requested file.
///
/// The server process is the only place that knows about multiple engines. Routing owns path/root
/// decisions, while the registry owns engine lifecycle slots and RPC clients.
#[derive(Clone, Debug)]
pub(crate) struct EngineRegistry {
    lsp_client: LspClient,
    client_status: ClientStatusPublisher,
    editor: EditorStateHandle,
    pub(crate) dependencies: FileDependencies,
    inner: Arc<Mutex<EngineRegistryInner>>,
}

impl EngineRegistry {
    /// Use the enclosing Cargo workspace for both engine routing and native file watching.
    pub(crate) fn resolve_workspace_folders(
        folders: &[NormalizedPathBuf],
    ) -> anyhow::Result<Vec<NormalizedPathBuf>> {
        let mut roots = Vec::new();
        for folder in folders {
            // Starting from a member or its src directory should behave like opening the Cargo
            // workspace itself. Watching that root also keeps sibling packages and the workspace
            // manifest coherent with the engine's saved project.
            roots.push(
                DocumentOwner::locate_workspace_root(folder, folder)?
                    .unwrap_or_else(|| folder.clone()),
            );
        }
        roots.sort();
        roots.dedup();
        Ok(roots)
    }

    /// Creates a registry that can spawn engines and forward their notifications to the LSP client.
    pub(crate) fn new(
        lsp_client: LspClient,
        workspace_folders: Vec<NormalizedPathBuf>,
        config: ServerConfig,
        editor: EditorStateHandle,
        client_status_capabilities: ClientStatusCapabilities,
    ) -> Self {
        let client_status =
            ClientStatusPublisher::new(lsp_client.clone(), client_status_capabilities);
        Self {
            lsp_client,
            client_status,
            editor,
            dependencies: FileDependencies::new(&workspace_folders),
            inner: Arc::new(Mutex::new(EngineRegistryInner::new(
                workspace_folders,
                config,
            ))),
        }
    }

    /// Capture existing Rust source once; preserve graph- and deletion-shaped inputs as paths.
    async fn capture_external_project_changes(
        paths: Vec<NormalizedPathBuf>,
    ) -> anyhow::Result<SavedProjectChanges> {
        let mut captured_sources = Vec::new();
        let mut fs_path_changes = Vec::new();

        for path in paths {
            if path.as_path().extension().and_then(std::ffi::OsStr::to_str) != Some("rs") {
                fs_path_changes.push(path.into_path_buf());
                continue;
            }

            match tokio::fs::read_to_string(path.as_path()).await {
                Ok(text) => {
                    captured_sources.push(CapturedSourceInput::new(path.into_path_buf(), text));
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {
                    fs_path_changes.push(path.into_path_buf());
                }
                Err(error) => {
                    return Err(anyhow::anyhow!(
                        "read external Rust source `{}` before submission: {error}",
                        path.display()
                    ));
                }
            }
        }

        Ok(SavedProjectChanges::new(captured_sources, fs_path_changes))
    }

    /// Returns every ready engine client for lifecycle fan-out such as shutdown.
    pub(crate) async fn engine_clients(&self) -> Vec<EngineClient> {
        let inner = self.inner.lock().await;
        inner
            .engines
            .iter()
            .filter_map(|slot| {
                slot.ready()
                    .map(|engine| engine.process.engine_client().clone())
            })
            .collect()
    }

    /// Returns the currently active ready engine, if one has been selected.
    pub(crate) async fn active_engine(&self) -> anyhow::Result<Option<EngineClient>> {
        let inner = self.inner.lock().await;
        let Some(id) = inner.routing.active_id() else {
            return Ok(None);
        };
        match inner.engine(id) {
            Some(EngineSlot::Ready(engine)) => Ok(Some(engine.process.engine_client().clone())),
            Some(EngineSlot::Starting { .. }) | None => Ok(None),
            Some(EngineSlot::Failed { root, error }) => Err(anyhow::anyhow!(
                "rust-glancer engine for `{}` is unavailable: {error}",
                root.display()
            )),
        }
    }

    /// Prevents expected child exits during LSP shutdown from becoming user-facing failures.
    pub(crate) async fn begin_shutdown(&self) {
        self.inner.lock().await.begin_shutdown();
    }

    /// Routes a newly opened document and records exact file ownership until `didClose`.
    pub(crate) async fn open_document(
        &self,
        path: &Path,
    ) -> anyhow::Result<Option<OpenDocumentRoute>> {
        let path = NormalizedPathBuf::from_absolute(path).with_context(|| {
            format!("while normalizing opened document path {}", path.display())
        })?;
        // Yes, we do run `cargo locate-project` while holding the lock when a document opens.
        // It takes less than 100 ms, so waiting here is fine and keeps routing simple.
        // Doing giga-pupa-idiomatic code because Synchronous Operations Under Mutex Are Bad(tm)
        // makes no sense here until evidence proves otherwise (so far nobody complained).
        let owner = {
            let mut inner = self.inner.lock().await;
            DocumentOwner::new(&mut inner, &path)?
        };
        let Some(owner) = owner else {
            return Ok(None);
        };

        let id = owner.id();
        match self.engine_for_document_owner(owner).await {
            Ok(Some(engine_client)) => Ok(Some(OpenDocumentRoute::new(engine_client, path))),
            Ok(None) => {
                self.remove_open_file(&path, id).await;
                Ok(None)
            }
            Err(error) => {
                self.remove_open_file(&path, id).await;
                Err(error)
            }
        }
    }

    /// Forgets the route remembered while a document was open.
    pub(crate) async fn close_document(&self, path: &NormalizedPathBuf) {
        self.inner.lock().await.remove_open_file(path, None);
    }

    /// Mark every ready Cargo engine below one watched editor folder as updating.
    ///
    /// This happens on the first relevant filesystem event, before the watcher waits for a quiet
    /// period. It only touches already-known engines: a native event must not start a Cargo engine
    /// for a workspace the editor has never routed to.
    pub(crate) async fn begin_external_project_changes(
        &self,
        workspace_root: &NormalizedPathBuf,
    ) -> ExternalProjectChanges {
        let inner = self.inner.lock().await;
        let updates = inner
            .routing
            .engine_ids_for_workspace(workspace_root)
            .filter_map(|id| {
                let EngineSlot::Ready(engine) = inner.engine(id)? else {
                    return None;
                };
                Some((id, engine.process.engine_client().begin_project_update()))
            })
            .collect();

        ExternalProjectChanges { updates }
    }

    /// Finish one settled watcher burst against the ready engines that own its paths.
    ///
    /// `changes` carries the project updates acquired before the settle delay. Each routed RPC
    /// completes its matching update as success or failure. Updates for filtered paths fall
    /// out of scope as cancellations and therefore preserve any older failure.
    pub(crate) async fn finish_external_project_changes(
        &self,
        paths: Vec<NormalizedPathBuf>,
        mut changes: ExternalProjectChanges,
    ) {
        // One editor workspace folder can contain several Cargo roots. Route and deduplicate the
        // settled paths under one registry snapshot; unknown or non-ready engines stay untouched.
        let paths_by_engine = {
            let inner = self.inner.lock().await;
            let mut grouped =
                BTreeMap::<EngineId, (EngineClient, UniqueVec<NormalizedPathBuf>)>::new();

            let mut route = |id, path| {
                let Some(EngineSlot::Ready(engine)) = inner.engine(id) else {
                    return;
                };
                let (_, paths) = grouped
                    .entry(id)
                    .or_insert_with(|| (engine.process.engine_client().clone(), UniqueVec::new()));
                paths.push(path);
            };
            for path in paths {
                if is_rust_or_cargo_file(path.as_path()) {
                    if let Some(id) = inner.routing.engine_id_for_known_root_path(&path) {
                        route(id, path);
                    }
                } else {
                    // A file can be shared by several Cargo projects or live outside the
                    // Cargo root that read it. Route the change to the actual readers.
                    for id in self.dependencies.owners(path.as_path()) {
                        route(id, path.clone());
                    }
                }
            }

            grouped
                .into_iter()
                .map(|(id, (engine_client, paths))| (id, engine_client, paths.into_vec()))
                .collect::<Vec<_>>()
        };

        // The watcher already published updating status before waiting for quiet. Transfer each
        // early update to its RPC so cancellation cannot publish readiness while an accepted
        // engine mutation is still queued or running.
        for (id, engine_client, paths) in paths_by_engine {
            let update = changes
                .updates
                .remove(&id)
                .unwrap_or_else(|| engine_client.begin_project_update());

            Self::send_external_changes(id, &engine_client, update, paths).await;
        }
        // Remaining guards belong to paths that were filtered out or lost their ready engine. Their
        // `Drop` implementation cancels the update without treating it as a successful retry.
    }

    async fn send_external_changes(
        id: EngineId,
        engine_client: &EngineClient,
        update: EngineProjectUpdate,
        paths: Vec<NormalizedPathBuf>,
    ) {
        // Existing Rust sources become immutable request values here. The engine rebuilds from
        // these exact bytes, then independently validates them against disk immediately before
        // publication. Missing sources remain path-shaped because deletion and discovery need
        // the project layer to interpret the filesystem transition.
        let request = match Self::capture_external_project_changes(paths).await {
            Ok(request) => request,
            Err(error) => {
                update.fail(&error);
                tracing::warn!(
                    engine_id = id.index(),
                    error = %format!("{error:#}"),
                    "failed to capture external project changes"
                );
                return;
            }
        };
        let result = engine_client
            .call_with_project_update(
                update,
                "external_project_changes",
                |engine_client, request_context| async move {
                    engine_client
                        .external_project_changes(request_context, request)
                        .await
                },
            )
            .await;
        if let Err(error) = result {
            tracing::warn!(
                engine_id = id.index(),
                error = %format!("{error:#}"),
                "failed to apply external project changes"
            );
        }
    }

    async fn engine_for_document_owner(
        &self,
        owner: DocumentOwner,
    ) -> anyhow::Result<Option<EngineClient>> {
        let id = owner.id();
        tracing::trace!(
            engine_id = id.index(),
            source = ?owner.source(),
            "resolved document owner"
        );

        let route = owner.into_route();
        self.activate_workspace(id).await;

        let engine_client = match route {
            ReservedEngineRoute::Existing(id) => self.engine_for_existing_id(id).await?,
            ReservedEngineRoute::Spawn(start) => Some(self.start_reserved_engine(*start).await?),
        };
        Ok(engine_client)
    }

    async fn remove_open_file(&self, path: &NormalizedPathBuf, id: EngineId) {
        let mut inner = self.inner.lock().await;
        inner.remove_open_file(path, Some(id));
    }

    async fn activate_workspace(&self, id: EngineId) {
        let status = {
            let mut inner = self.inner.lock().await;
            inner.set_active_id(id);
            inner.workspace_status_update()
        };

        self.client_status.active_workspace_changed(status).await;
    }

    /// Materializes a reserved engine id into a ready engine process.
    async fn start_reserved_engine(
        &self,
        start: ReservedEngineStart,
    ) -> anyhow::Result<EngineClient> {
        self.client_status.workspace_indexing(&start.root).await;
        let (sender, mut observed_files) = mpsc::unbounded_channel();
        let publisher =
            NotificationsPublisher::new(self.lsp_client.clone(), self.editor.clone(), sender);
        let spawned = Self::spawn_engine(start.root.clone(), start.config, publisher).await;
        let (engine, exit_monitor) = match spawned {
            Ok(engine) => engine,
            Err(error) => {
                self.mark_failed(start.id, start.root, &error).await;
                return Err(error);
            }
        };
        let engine_client = engine.process.engine_client().clone();

        // Every engine follows the same lifecycle: protocol initialize first, then the
        // post-initialize notification before it can be observed as ready by request routing.
        if let Err(error) = engine_client
            .call_unconditional("initialized", |engine_client, request_context| async move {
                engine_client.initialized(request_context).await
            })
            .await
        {
            engine_client
                .notify("shutdown", |engine_client, request_context| async move {
                    engine_client.shutdown(request_context).await
                })
                .await;
            self.mark_failed(start.id, start.root, &error).await;
            return Err(error);
        }

        self.mark_ready(start.id, start.root.clone(), engine).await;

        // Notifications can arrive during initialization. Wait until this engine can
        // accept a catch-up update before installing its subscriptions.
        let dependencies = self.dependencies.clone();
        let client = engine_client.clone();
        let id = start.id;
        tokio::spawn(async move {
            while let Some(files) = observed_files.recv().await {
                let changed = dependencies.register(id, files);
                if !changed.is_empty() {
                    Self::send_external_changes(
                        id,
                        &client,
                        client.begin_project_update(),
                        changed,
                    )
                    .await;
                }
            }
            dependencies.remove_engine(id);
        });

        let inner = Arc::downgrade(&self.inner);
        let lsp_client = self.lsp_client.clone();
        let client_status = self.client_status.clone();
        let root = start.root;
        // This is deliberately supervision, not recovery. An engine panic is a bug that should stay
        // visible enough to report and fix, while automatic replacement would risk hiding the real
        // problem or confusing server-side routing state.
        // Once startup succeeds, this task is the whole supervision layer for the child process:
        // it waits for one terminal event and marks the ready engine failed.
        tokio::spawn(async move {
            let Some(exit) = exit_monitor.wait().await else {
                return;
            };

            Self::mark_exited(inner, lsp_client, client_status, id, root, exit).await;
        });

        Ok(engine_client)
    }

    /// Returns a ready engine RPC client for an existing id, waiting if startup is still in progress.
    async fn engine_for_existing_id(&self, id: EngineId) -> anyhow::Result<Option<EngineClient>> {
        loop {
            let wait = {
                let inner = self.inner.lock().await;
                match inner.engine(id) {
                    Some(EngineSlot::Ready(engine)) => {
                        let engine_client = engine.process.engine_client().clone();
                        return Ok(Some(engine_client));
                    }
                    // Create the waiter under the publication lock. `notify_waiters` keeps no
                    // permit, so creating it after unlock could miss the startup transition.
                    Some(EngineSlot::Starting { notify, .. }) => {
                        Some(notify.clone().notified_owned())
                    }
                    Some(EngineSlot::Failed { root, error }) => {
                        return Err(anyhow::anyhow!(
                            "rust-glancer engine for `{}` is unavailable: {error}",
                            root.display()
                        ));
                    }
                    None => return Ok(None),
                }
            };

            // Existing ids can point at a reserved-but-not-ready slot. Wait outside the registry
            // lock so the task that is starting the engine can mark the slot ready or failed.
            wait.expect("starting engine should provide notification")
                .await;
        }
    }

    /// Replaces a starting slot with a ready process and wakes waiters.
    async fn mark_ready(&self, id: EngineId, root: PathBuf, engine: EngineEntry) {
        let project_status = engine.process.engine_client().project_status_changes();
        let warning = engine.warning;
        let (notify, status) = {
            let mut inner = self.inner.lock().await;
            let notify = inner
                .engine(id)
                .and_then(EngineSlot::notify)
                .expect("reserved engine slot should be starting");
            inner.engines[id.index()] = EngineSlot::Ready(engine);
            let status = inner.workspace_status_update();
            (notify, status)
        };
        notify.notify_waiters();
        self.client_status.workspace_ready(&root, warning).await;
        self.client_status.active_workspace_changed(status).await;
        self.spawn_project_status_monitor(id, root, project_status);
    }

    /// Republish active-workspace status when a ready process starts or finishes foreground work.
    fn spawn_project_status_monitor(
        &self,
        id: EngineId,
        root: PathBuf,
        mut project_status: tokio::sync::watch::Receiver<EngineProjectStatus>,
    ) {
        let inner = Arc::downgrade(&self.inner);
        let client_status = self.client_status.clone();
        tokio::spawn(async move {
            while project_status.changed().await.is_ok() {
                let project_status = project_status.borrow_and_update().clone();
                let Some(inner) = inner.upgrade() else {
                    return;
                };
                let (status, warning) = {
                    let mut inner = inner.lock().await;
                    let Some(EngineSlot::Ready(engine)) = inner.engine(id) else {
                        return;
                    };
                    let warning = engine.warning;
                    (inner.workspace_status_update(), warning)
                };
                match project_status {
                    EngineProjectStatus::Ready => {
                        client_status.workspace_ready(&root, warning).await
                    }
                    EngineProjectStatus::Updating => {
                        client_status.workspace_indexing(&root).await;
                    }
                    EngineProjectStatus::Failed(error) => {
                        client_status.workspace_failed(&root, error).await;
                    }
                }
                client_status.active_workspace_changed(status).await;
            }
        });
    }

    /// Replaces a starting slot with a failure and wakes waiters.
    async fn mark_failed(&self, id: EngineId, root: PathBuf, error: &anyhow::Error) {
        let status_error = Arc::<str>::from(format!("{error:#}"));
        tracing::error!(
            engine_id = id.index(),
            root = %root.display(),
            error = %status_error,
            "rust-glancer engine failed to initialize"
        );
        let status_root = root.clone();
        let (notify, status) = {
            let mut inner = self.inner.lock().await;
            let notify = inner.engine(id).and_then(EngineSlot::notify);
            inner.engines[id.index()] = EngineSlot::Failed {
                root,
                error: Arc::clone(&status_error),
            };
            let status = inner.workspace_status_update();
            (notify, status)
        };
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
        self.client_status
            .workspace_unavailable(&status_root, status_error)
            .await;
        self.client_status.active_workspace_changed(status).await;
    }

    async fn mark_exited(
        inner: Weak<Mutex<EngineRegistryInner>>,
        lsp_client: LspClient,
        client_status: ClientStatusPublisher,
        id: EngineId,
        root: PathBuf,
        exit: EngineProcessExit,
    ) {
        let Some(inner) = inner.upgrade() else {
            return;
        };
        let error = exit.failure_message();
        let status = {
            let mut inner = inner.lock().await;
            if inner.shutting_down() {
                return;
            }

            match inner.engine(id) {
                Some(EngineSlot::Ready(_)) => {
                    inner.engines[id.index()] = EngineSlot::Failed {
                        root: root.clone(),
                        error: Arc::from(error.as_str()),
                    };
                    inner.workspace_status_update()
                }
                _ => {
                    return;
                }
            }
        };

        tracing::error!(
            engine_id = id.index(),
            root = %root.display(),
            error = %error,
            "rust-glancer engine became unavailable"
        );
        lsp_client
            .log_message(MessageType::Error, format!("Rust Glancer {error}"))
            .await;
        client_status
            .workspace_unavailable(&root, Arc::<str>::from(error))
            .await;
        client_status.active_workspace_changed(status).await;
    }

    /// Spawns the engine subprocess and sends its protocol initialize request.
    async fn spawn_engine(
        root: PathBuf,
        config: EngineConfig,
        publisher: NotificationsPublisher,
    ) -> anyhow::Result<(EngineEntry, EngineProcessExitMonitor)> {
        let (process, exit_monitor) =
            EngineProcess::spawn(publisher, &root, Self::engine_id(&root)).await?;
        let initialize_root = root.clone();
        let initialized = process
            .engine_client()
            .call_unconditional(
                "initialize",
                move |engine_client, request_context| async move {
                    engine_client
                        .initialize(request_context, initialize_root, config)
                        .await
                },
            )
            .await?;

        let warning = initialized.sysroot_issue.map(|issue| match issue {
            SysrootIssue::CompilerQueryFailed => {
                "Could not locate the standard library. Check `rustc --print sysroot` in this workspace and restart Rust Glancer."
            }
            SysrootIssue::InstallationFailed => {
                "Automatic rust-src installation failed. Install rust-src for this workspace's toolchain and restart Rust Glancer."
            }
            SysrootIssue::MissingSources => {
                "rustup reported success, but rust-src is still missing or incomplete. Check that rustup and rustc use the same toolchain and restart Rust Glancer."
            }
        });
        tracing::info!(root = %root.display(), "engine initialize RPC completed");
        Ok((EngineEntry { process, warning }, exit_monitor))
    }

    fn engine_id(root: &Path) -> String {
        root.file_name()
            .and_then(|name| name.to_str())
            .filter(|name| !name.is_empty())
            .unwrap_or("unknown")
            .to_string()
    }
}

/// Engine ownership plus the project-source identity selected while routing one open document.
///
/// The editor URI can outlive its filesystem spelling: a rename or removal after `didOpen` must
/// not force later analysis to rediscover which source the open session originally addressed.
#[derive(Clone, Debug)]
pub(crate) struct OpenDocumentRoute {
    engine_client: EngineClient,
    source_path: NormalizedPathBuf,
}

impl OpenDocumentRoute {
    pub(crate) fn new(engine_client: EngineClient, source_path: NormalizedPathBuf) -> Self {
        Self {
            engine_client,
            source_path,
        }
    }

    pub(crate) fn engine_client(&self) -> &EngineClient {
        &self.engine_client
    }

    pub(crate) fn source_path(&self) -> &NormalizedPathBuf {
        &self.source_path
    }
}

/// Foreground project updates held while one native watcher burst settles and rebuilds.
///
/// The watcher is scoped to an editor workspace folder, which may contain several already-started
/// Cargo engines. Keeping their updates together lets every affected status change happen before
/// the watcher waits for quiet. An update that finds no forwarded path is dropped as cancelled, so
/// filtering a watcher event cannot accidentally clear an older failed status.
#[must_use = "external project changes must be forwarded after the watcher settles"]
#[derive(Debug)]
pub(crate) struct ExternalProjectChanges {
    updates: BTreeMap<EngineId, EngineProjectUpdate>,
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use rg_lsp_proto::EngineConfig;
    use test_fixture::{CrateFixture, fixture_crate};
    use tower_lsp_server::{
        ClientSocket, LanguageServer, LspService,
        gen_lsp_types::{InitializeParams, InitializeResult},
        jsonrpc::Result,
    };

    use super::{document_owner::DocumentOwnerSource, *};
    use crate::client_status::ActiveWorkspaceState;

    const WORKSPACE_FIXTURE: &str = r#"
//- /workspace/Cargo.toml
[workspace]
members = ["project_a"]
resolver = "3"

//- /workspace/project_a/Cargo.toml
[package]
name = "project_a"
version = "0.1.0"
edition = "2024"

[dependencies]
project_b = { path = "../libs/project_b" }

//- /workspace/project_a/src/lib.rs
pub struct ProjectA;

//- /workspace/libs/project_b/Cargo.toml
[package]
name = "project_b"
version = "0.1.0"
edition = "2024"

//- /workspace/libs/project_b/src/lib.rs
pub struct ProjectB;
"#;

    #[test]
    fn member_and_source_folders_route_to_the_enclosing_cargo_workspace() {
        let fixture = fixture_crate(WORKSPACE_FIXTURE);
        let workspace = normalized(fixture.path("workspace"));
        // Cargo only knows project_b is a member through project_a's path dependency.
        // Opening it first must still start the engine for the whole workspace.
        let document = normalized(fixture.path("workspace/libs/project_b/src/lib.rs"));
        let folders = [
            "workspace",
            "workspace/project_a",
            "workspace/project_a/src",
            "workspace/libs/project_b/src",
        ]
        .map(|path| normalized(fixture.path(path)));
        let roots = EngineRegistry::resolve_workspace_folders(&folders)
            .expect("Cargo should discover the shared workspace");
        assert_eq!(
            roots,
            std::slice::from_ref(&workspace),
            "folders in one Cargo workspace should share a root"
        );

        for folder in folders {
            let roots = EngineRegistry::resolve_workspace_folders(std::slice::from_ref(&folder))
                .expect("Cargo should discover the enclosing workspace");
            assert_eq!(
                roots,
                std::slice::from_ref(&workspace),
                "opening {} should resolve the enclosing workspace",
                folder.display()
            );

            let mut inner = EngineRegistryInner::new(
                roots,
                ServerConfig::from_engine_config(EngineConfig::default()),
            );
            let owner = DocumentOwner::new(&mut inner, &document)
                .expect("member document should route through Cargo")
                .expect("member document should have an owner");
            let ReservedEngineRoute::Spawn(start) = owner.into_route() else {
                panic!("opening the first document should start a workspace engine");
            };
            assert_eq!(start.root, workspace.as_path());
        }
    }

    #[tokio::test]
    async fn watcher_captures_existing_rust_text_and_preserves_graph_or_deletion_paths() {
        let fixture = fixture_crate(WORKSPACE_FIXTURE);
        let source = normalized(fixture.path("workspace/project_a/src/lib.rs"));
        let manifest = normalized(fixture.path("workspace/project_a/Cargo.toml"));
        let deleted_source = normalized(fixture.path("workspace/project_a/src/deleted.rs"));
        std::fs::write(&source, "pub struct Captured;\n")
            .expect("watcher fixture source should be writable");

        let changes = EngineRegistry::capture_external_project_changes(vec![
            source.clone(),
            manifest.clone(),
            deleted_source.clone(),
        ])
        .await
        .expect("ordinary watcher inputs should be captured");
        std::fs::write(&source, "pub struct Later;\n")
            .expect("disk should be able to advance after capture");

        assert_eq!(changes.captured_sources().len(), 1);
        assert_eq!(changes.captured_sources()[0].path(), source.as_path());
        assert_eq!(
            changes.captured_sources()[0].text(),
            "pub struct Captured;\n",
            "the RPC must retain the value from watcher capture"
        );
        assert_eq!(
            changes.fs_paths(),
            [manifest.into_path_buf(), deleted_source.into_path_buf()]
        );
    }

    #[tokio::test]
    async fn open_document_records_owner_before_engine_startup_completes() {
        let fixture = fixture_crate(WORKSPACE_FIXTURE);
        let (service, _socket) = initialized_service(&fixture);
        let registry = &service.inner().registry;
        let document = normalized(fixture.path("workspace/project_a/src/lib.rs"));

        let owner = {
            let mut inner = registry.inner.lock().await;
            DocumentOwner::new(&mut inner, &document)
                .expect("open document should route through Cargo workspace")
                .expect("workspace document should have an owner")
        };
        let cached_owner = {
            let inner = registry.inner.lock().await;
            inner.open_file_owner(&document)
        };

        assert!(matches!(
            owner.source(),
            DocumentOwnerSource::CargoWorkspace
        ));
        assert_eq!(cached_owner, Some(owner.id()));
        assert!(matches!(
            registry.inner.lock().await.engine(owner.id()),
            Some(EngineSlot::Starting { .. })
        ));
    }

    #[tokio::test]
    async fn outside_workspace_document_does_not_invoke_cargo_locate_project() {
        let fixture = fixture_crate(&format!(
            "{WORKSPACE_FIXTURE}\n{}",
            r#"
//- /external/Cargo.toml
this is not a valid Cargo manifest

//- /external/src/lib.rs
pub struct External;
"#,
        ));
        let (service, _socket) = initialized_service(&fixture);
        let registry = &service.inner().registry;
        let document = normalized(fixture.path("external/src/lib.rs"));

        let owner = {
            let mut inner = registry.inner.lock().await;
            DocumentOwner::new(&mut inner, &document)
                .expect("outside workspace document should not run cargo locate-project")
        };

        assert!(owner.is_none());
    }

    #[tokio::test]
    async fn active_workspace_status_tracks_reserved_engine_lifecycle() {
        let fixture = fixture_crate(WORKSPACE_FIXTURE);
        let (service, _socket) = initialized_service(&fixture);
        let registry = &service.inner().registry;
        let document = normalized(fixture.path("workspace/project_a/src/lib.rs"));
        let workspace_root = normalized(fixture.path("workspace")).into_path_buf();

        let owner = {
            let mut inner = registry.inner.lock().await;
            DocumentOwner::new(&mut inner, &document)
                .expect("open document should route through Cargo workspace")
                .expect("workspace document should have an owner")
        };
        let id = owner.id();

        let indexing = {
            let mut inner = registry.inner.lock().await;
            inner.set_active_id(id);
            inner.workspace_status_update()
        }
        .expect("new active workspace status should be published");
        assert_eq!(indexing.root, workspace_root);
        assert_eq!(indexing.state, ActiveWorkspaceState::Indexing);
        assert_eq!(indexing.message, None);

        let duplicate = {
            let mut inner = registry.inner.lock().await;
            inner.set_active_id(id);
            inner.workspace_status_update()
        };
        assert_eq!(duplicate, None);

        let failed = {
            let mut inner = registry.inner.lock().await;
            inner.engines[id.index()] = EngineSlot::Failed {
                root: workspace_root.clone(),
                error: Arc::from("startup failed"),
            };
            inner.workspace_status_update()
        }
        .expect("changed active workspace status should be published");
        assert_eq!(failed.root, workspace_root);
        assert_eq!(failed.state, ActiveWorkspaceState::Failed);
        assert_eq!(failed.message.as_deref(), Some("startup failed"));
    }

    #[tokio::test]
    async fn active_engine_reports_failed_slot() {
        let fixture = fixture_crate(WORKSPACE_FIXTURE);
        let (service, _socket) = initialized_service(&fixture);
        let registry = &service.inner().registry;
        let document = normalized(fixture.path("workspace/project_a/src/lib.rs"));
        let workspace_root = normalized(fixture.path("workspace")).into_path_buf();

        let id = {
            let mut inner = registry.inner.lock().await;
            let owner = DocumentOwner::new(&mut inner, &document)
                .expect("open document should route through Cargo workspace")
                .expect("workspace document should have an owner");
            inner.set_active_id(owner.id());
            inner.engines[owner.id().index()] = EngineSlot::Failed {
                root: workspace_root.clone(),
                error: Arc::from("engine process exited unexpectedly: exit status: 101"),
            };
            owner.id()
        };

        let error = registry
            .active_engine()
            .await
            .expect_err("failed active engine should be user-visible");

        assert_eq!(id.index(), 0);
        assert_eq!(
            error.to_string(),
            format!(
                "rust-glancer engine for `{}` is unavailable: engine process exited unexpectedly: exit status: 101",
                workspace_root.display()
            )
        );
    }

    fn initialized_service(fixture: &CrateFixture) -> (LspService<TestBackend>, ClientSocket) {
        let root = normalized(fixture.path("workspace"));
        let workspace_folders = vec![root];
        let (service, socket) = LspService::new(|client| TestBackend {
            registry: EngineRegistry::new(
                client,
                workspace_folders.clone(),
                ServerConfig::from_engine_config(EngineConfig::default()),
                EditorStateHandle::default(),
                ClientStatusCapabilities::default(),
            ),
        });

        (service, socket)
    }

    fn normalized(path: impl AsRef<Path>) -> NormalizedPathBuf {
        NormalizedPathBuf::from_absolute(path).expect("test path should normalize")
    }

    #[derive(Debug)]
    struct TestBackend {
        registry: EngineRegistry,
    }

    impl LanguageServer for TestBackend {
        async fn initialize(&self, _params: InitializeParams) -> Result<InitializeResult> {
            Ok(InitializeResult::default())
        }

        async fn shutdown(&self) -> Result<()> {
            Ok(())
        }
    }
}
