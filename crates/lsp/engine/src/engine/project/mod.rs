//! Keeps the saved `Project` on the engine thread and changes it in command order.
//!
//! Queries borrow this project and load the results they need within an operation. Saves and
//! file-watcher events build and publish a new project generation. These
//! operations share one command lane, so the project is never mutated by competing workers.
//!
//! A filesystem burst can keep changing after a watcher command reaches the engine. Project
//! construction reports that race as a typed stale-source error. The coordinator waits for another
//! quiet window and retries the same mutation on the lane; it never publishes the rejected
//! candidate. Retries are bounded so continuous writers cannot keep
//! every later lifecycle command out of the single dispatcher lane forever.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, mpsc::Sender},
    thread,
    time::{Duration, Instant},
};

use anyhow::Context as _;
use rg_lsp_proto::{ObservedFile, OpenDocumentsRevision, ProjectInitialization, SysrootIssue};
use rg_project::{AnalysisChangeSummary, Project, ProjectMemoryHooks, SavedFileChange};
use rg_workspace::{CargoMetadataTarget, SysrootError, SysrootSources, WorkspaceMetadata};

use crate::{
    engine::{QueuedEngineCommand, command::EngineCommand},
    memory::{MemoryControl, ProjectMemoryReporter, format_bytes},
};

mod config;
mod observed_files;
mod state;

pub(crate) use self::config::ProjectConfiguration;
use self::{observed_files::ObservedFiles, state::ProjectState};

// A watcher batch can become stale again while its replacement project is being built. Waiting
// for one more quiet window avoids rebuilding in a tight loop while a checkout or agent edit is
// still landing.
const STALE_SOURCE_RETRY_DELAY: Duration = if cfg!(test) {
    // Unit tests inject source changes synchronously at rebuild boundaries.
    Duration::ZERO
} else {
    Duration::from_millis(600)
};
// One stale attempt is common when a watcher fires in the middle of a multi-file write. Three
// retries leave room for the burst to settle and for the retry scan to collect its remaining paths,
// while still putting a finite bound on how long one command can own the engine lane.
const MAX_STALE_SOURCE_RETRIES: usize = 3;

/// The only type allowed to access the saved project on the engine thread.
///
/// Queries and saved file changes pass through this owner in command order. If a query discovers
/// that disk has newer text, this owner marks the
/// project stale so later queries stop until the queued file change publishes a replacement.
#[derive(Debug)]
pub(super) struct ProjectCoordinator {
    project: ProjectState,
    command_sender: Sender<QueuedEngineCommand>,
    stale_source: Option<PathBuf>,
    editor_revision: OpenDocumentsRevision,
    memory_hooks: Arc<dyn ProjectMemoryHooks>,
    observed_files: Arc<ObservedFiles>,
}

impl ProjectCoordinator {
    pub(super) fn new(
        sender: Sender<QueuedEngineCommand>,
        memory_control: Arc<dyn MemoryControl>,
    ) -> Self {
        let memory_hooks = Arc::new(ProjectMemoryReporter::new(memory_control.clone()));
        Self {
            project: ProjectState::new(),
            command_sender: sender,
            stale_source: None,
            editor_revision: OpenDocumentsRevision::new(0),
            memory_hooks,
            observed_files: Arc::default(),
        }
    }

    pub(super) fn take_observed_files(&self) -> Vec<ObservedFile> {
        self.observed_files.take_pending()
    }

    /// Async request submission can overtake a close. Keep a watermark so an older request cannot
    /// reinstall the capture after its lifecycle invalidation has released it.
    pub(super) fn invalidate_editor_snapshot(
        &mut self,
        revision: OpenDocumentsRevision,
    ) -> anyhow::Result<()> {
        self.editor_revision = self.editor_revision.max(revision);
        if self.project.is_initialized() {
            self.project.saved_project()?.release_editor_snapshot();
        }
        Ok(())
    }

    pub(super) fn editor_revision(&self) -> OpenDocumentsRevision {
        self.editor_revision
    }

    /// Build declarations and configured bodies before publishing a queryable project.
    /// If workspace files change during indexing, only a coherent attempt is published.
    pub(super) fn initialize(
        &mut self,
        root: PathBuf,
        configuration: ProjectConfiguration,
    ) -> anyhow::Result<ProjectInitialization> {
        let started = Instant::now();
        let configured_target = match configuration.cargo_metadata_config.target() {
            CargoMetadataTarget::Auto => "auto",
            CargoMetadataTarget::Triple(target) => target.as_str(),
        };
        tracing::info!(
            root = %root.display(),
            cargo_target = configured_target,
            cargo_all_features = configuration.cargo_metadata_config.all_features_enabled(),
            cargo_no_default_features = configuration.cargo_metadata_config.no_default_features_enabled(),
            cargo_features = ?configuration.cargo_metadata_config.features(),
            cfg_test = configuration.workspace_lowering_config.is_cfg_test_enabled(),
            cfg_atoms = ?configuration.workspace_lowering_config.cfg_atoms(),
            reuse_cache = configuration.reuse_cache,
            "starting workspace indexing"
        );

        let manifest_path = root.join("Cargo.toml");
        if !manifest_path.exists() {
            anyhow::bail!(
                "workspace root {} does not contain Cargo.toml",
                root.display()
            );
        }

        // First turn client configuration and Cargo metadata into the project-domain workspace.
        let metadata_started = Instant::now();
        let metadata = configuration
            .cargo_metadata_config
            .load_metadata_with_target_cfg(&root, Some(&root))
            .context("load Cargo metadata")?;
        tracing::info!(
            package_count = metadata.metadata.packages.len(),
            elapsed_ms = metadata_started.elapsed().as_millis(),
            "cargo metadata finished"
        );

        let workspace =
            WorkspaceMetadata::lower(metadata, configuration.workspace_lowering_config.clone())
                .context("normalize Cargo metadata")?;
        let cargo_build_outputs = workspace.cargo_build_output_stats();
        tracing::info!(
            target_directories = cargo_build_outputs.target_directories(),
            dep_info_directories = cargo_build_outputs.dep_info_directories(),
            dep_info_files = cargo_build_outputs.dep_info_files(),
            build_script_packages = cargo_build_outputs.build_script_packages(),
            matched_rustc_units = cargo_build_outputs.matched_rustc_units(),
            build_output_candidates = cargo_build_outputs.build_output_candidates(),
            selected_packages = cargo_build_outputs.selected_packages(),
            generated_files = cargo_build_outputs.generated_files(),
            generated_bytes = cargo_build_outputs.generated_bytes(),
            scan_duration_ms = cargo_build_outputs.scan_duration().as_millis(),
            "passive Cargo build-output scan finished"
        );
        let workspace_root = workspace.workspace_root().to_path_buf();
        let discovery = configuration
            .discover_sysroot
            .then(|| SysrootSources::discover(&workspace_root));
        // Protocol fixtures supply the shared fake std explicitly, without changing process-wide
        // toolchain discovery or adding test configuration to the client protocol.
        #[cfg(test)]
        let discovery = configuration.sysroot_sources.clone().map(Ok).or(discovery);

        let (sysroot, sysroot_issue) = match discovery {
            Some(Ok(sources)) => {
                tracing::info!(
                    library_root = %sources.library_root().display(),
                    "sysroot sources discovered"
                );
                (Some(sources), None)
            }
            Some(Err(error)) => {
                tracing::warn!(%error, "continuing without standard library sources");
                let issue = match error {
                    SysrootError::Rustc(_) => SysrootIssue::CompilerQueryFailed,
                    SysrootError::Install(_) => SysrootIssue::InstallationFailed,
                    SysrootError::MissingSources(_) => SysrootIssue::MissingSources,
                };
                (None, Some(issue))
            }
            None => {
                tracing::info!("sysroot source discovery disabled");
                (None, None)
            }
        };
        let workspace = workspace.with_sysroot_sources(sysroot);
        let mut stale_retries = 0usize;
        let project = loop {
            let result = Project::builder(workspace.clone())
                .workspace_lowering_config(configuration.workspace_lowering_config.clone())
                .cargo_metadata_config(configuration.cargo_metadata_config.clone())
                .reuse_cache(configuration.reuse_cache)
                .memory_hooks(Arc::clone(&self.memory_hooks))
                .path_observer(self.observed_files.clone())
                .build();
            match result {
                Ok(project) => break project,
                Err(error) => {
                    let Some(_) = Self::wait_for_stale_source_retry(
                        "initial workspace indexing",
                        stale_retries,
                        &error,
                    ) else {
                        return Err(error).context("build LSP analysis project");
                    };
                    stale_retries = stale_retries.saturating_add(1);
                }
            }
        };
        self.project.replace_saved(project);
        self.stale_source = None;
        let project = self.project.saved_project()?;
        Self::log_project_build(project, "initial index");
        tracing::info!(
            workspace_root = %workspace_root.display(),
            elapsed_ms = started.elapsed().as_millis(),
            stale_retries,
            "workspace indexing finished"
        );

        Ok(ProjectInitialization {
            generation: self.project.generation(),
            sysroot_issue,
        })
    }

    /// Rebuild the whole saved workspace before publishing the new generation.
    ///
    /// Source races are retried before this method returns, keeping the caller's foreground update
    /// live until a coherent replacement has actually been published. If files
    /// keep changing through the retry limit, the old generation remains published and the caller
    /// receives the stale-source error; a later watcher batch can try again from the queue.
    pub(super) fn reindex_workspace(&mut self) -> anyhow::Result<()> {
        let started = Instant::now();
        let mut stale_retries = 0usize;

        tracing::info!("manual workspace reindex started");
        loop {
            match self.project.mutate_saved(Project::reindex_workspace) {
                Ok(()) => break,
                Err(error) => {
                    let Some(_) = Self::wait_for_stale_source_retry(
                        "manual workspace reindex",
                        stale_retries,
                        &error,
                    ) else {
                        return Err(error).context("reindex workspace");
                    };
                    stale_retries = stale_retries.saturating_add(1);
                }
            }
        }
        self.stale_source = None;
        let project = self.project.saved_project()?;
        Self::log_project_build(project, "manual reindex");
        tracing::info!(
            elapsed_ms = started.elapsed().as_millis(),
            stale_retries,
            "manual workspace reindex finished"
        );

        Ok(())
    }

    /// Publish exact captured Rust source and graph/discovery paths as one saved transaction.
    ///
    /// A stale path that already has a captured value rejects the proposal instead of silently
    /// replacing it with newer disk contents. Other project sources can still use the bounded
    /// settled-burst retry path while preserving every explicitly captured input.
    pub(super) fn saved_project_changes(
        &mut self,
        changes: Vec<SavedFileChange>,
    ) -> anyhow::Result<u64> {
        let started = Instant::now();
        let (summary, applied_changes, stale_retries) = self
            .apply_saved_project_changes("saved project changes", changes)
            .context("apply saved project changes")?;
        self.stale_source = None;

        tracing::info!(
            applied_changes,
            changed_files = summary.changed_files.len(),
            changed_crates = summary.changed_crates.len(),
            stale_retries,
            saved_project_generation = self.project.generation(),
            elapsed_ms = started.elapsed().as_millis(),
            "saved project changes finished"
        );
        let project = self.project.saved_project()?;
        if summary.changed_files.is_empty() && summary.changed_crates.is_empty() {
            Self::log_project_snapshot(project, "after saved project changes");
        } else {
            Self::log_project_build(project, "after saved project changes");
        }

        Ok(self.project.generation())
    }

    /// Repair the one path whose saved revision a query proved stale.
    pub(super) fn recover_stale_source(&mut self, path: PathBuf) -> anyhow::Result<()> {
        self.saved_project_changes(vec![SavedFileChange::fs_path(path)])
            .map(|_| ())
            .context("recover stale saved source")
    }

    /// Apply one candidate batch, retrying only sources that were not explicitly captured.
    fn apply_saved_project_changes(
        &mut self,
        operation: &'static str,
        mut changes: Vec<SavedFileChange>,
    ) -> anyhow::Result<(AnalysisChangeSummary, usize, usize)> {
        let captured_paths = changes
            .iter()
            .filter_map(|change| {
                change
                    .captured_source()
                    .map(|captured| captured.path().to_path_buf())
            })
            .collect::<std::collections::BTreeSet<_>>();
        let mut stale_retries = 0usize;

        loop {
            let result = self
                .project
                .mutate_saved(|project| project.apply_changes(changes.clone()));
            match result {
                Ok(summary) => return Ok((summary, changes.len(), stale_retries)),
                Err(error) => {
                    let Some(stale_path) = Project::stale_source_path(&error) else {
                        return Err(error);
                    };
                    if captured_paths.contains(stale_path) {
                        return Err(error).context("captured source no longer matches disk");
                    }
                    let Some(stale_path) =
                        Self::wait_for_stale_source_retry(operation, stale_retries, &error)
                    else {
                        return Err(error);
                    };
                    changes.push(SavedFileChange::fs_path(stale_path));

                    let scan_started = Instant::now();
                    match self.project.stale_saved_source_paths() {
                        Ok(stale_paths) => {
                            let discovered_paths = stale_paths.len();
                            for path in stale_paths {
                                if !captured_paths.contains(&path) {
                                    changes.push(SavedFileChange::fs_path(path));
                                }
                            }
                            tracing::debug!(
                                discovered_paths,
                                retry_path_count = changes.len(),
                                elapsed_ms = scan_started.elapsed().as_millis(),
                                "collected settled source changes for project retry"
                            );
                        }
                        Err(scan_error) => {
                            // The reported stale path is still enough for a correct retry. Keep
                            // this best-effort coalescing failure from replacing the typed build
                            // error that selected the recovery path in the first place.
                            tracing::debug!(
                                error = %format!("{scan_error:#}"),
                                elapsed_ms = scan_started.elapsed().as_millis(),
                                "could not collect additional stale sources for project retry"
                            );
                        }
                    }
                    stale_retries = stale_retries.saturating_add(1);
                }
            }
        }
    }

    pub(super) fn saved_project(&self) -> anyhow::Result<&Project> {
        self.project.saved_project()
    }

    /// Return the path that blocks new queries until saved-path recovery succeeds.
    pub(super) fn stale_source(&self) -> Option<&Path> {
        self.stale_source.as_deref()
    }

    /// Stop queries at one observed saved/disk mismatch and schedule normal path-change recovery.
    ///
    /// Recovery deliberately enters the tail of the command queue. A native watcher batch already
    /// waiting there can run first. Most importantly, the query that discovered the mismatch no
    /// longer rebuilds the whole workspace while files are still changing.
    pub(super) fn record_stale_source(&mut self, label: &'static str, path: &Path) {
        if self.stale_source.is_some() || !self.project.is_initialized() {
            return;
        }

        tracing::warn!(
            label,
            path = %path.display(),
            "analysis query observed a stale source generation; scheduling path recovery"
        );
        let path = path.to_path_buf();
        self.stale_source = Some(path.clone());

        // Recovery enters the tail of the same FIFO lane as saved transactions. No response
        // endpoint is needed because the query already returned an explicit source-changed error.
        let recovery = EngineCommand::RecoverStaleSource { path };
        if let Err(error) = self
            .command_sender
            .send(QueuedEngineCommand::new(recovery))
            .context("enqueue stale-source path recovery")
        {
            tracing::warn!(
                label,
                error = %format!("{error:#}"),
                "failed to schedule stale-source recovery"
            );
        }
    }

    /// Recognize a source-consistency race and wait before rebuilding from the newer disk state.
    ///
    /// Only typed stale/existence errors qualify; ordinary build failures return `None` immediately.
    /// Sleeping on the engine lane is intentional here: the foreground RPC remains pending when
    /// there is one, and no queued request can observe the rejected candidate between retries. The
    /// retry limit prevents that consistency guarantee from turning continuous writes into
    /// permanent ownership of the lane.
    fn wait_for_stale_source_retry(
        operation: &'static str,
        retry: usize,
        error: &anyhow::Error,
    ) -> Option<PathBuf> {
        let path = Project::stale_source_path(error)?.to_path_buf();
        if retry >= MAX_STALE_SOURCE_RETRIES {
            tracing::warn!(
                operation,
                attempts = retry.saturating_add(1),
                retry_limit = MAX_STALE_SOURCE_RETRIES,
                path = %path.display(),
                "saved project kept changing; stale-source retry limit reached"
            );
            return None;
        }

        tracing::info!(
            operation,
            retry = retry.saturating_add(1),
            path = %path.display(),
            delay_ms = STALE_SOURCE_RETRY_DELAY.as_millis(),
            "saved project changed during rebuild; waiting to retry"
        );
        thread::sleep(STALE_SOURCE_RETRY_DELAY);
        Some(path)
    }

    /// Log the retained project shape after a saved-state transition.
    fn log_project_snapshot(project: &Project, label: &'static str) {
        tracing::info!(label, stats = ?project.stats(), "project stats");

        if !tracing::enabled!(target: "rg_lsp_engine::memory", tracing::Level::DEBUG) {
            return;
        }

        // Retained-memory accounting walks the retained project state. Keep it opt-in so normal editor
        // logs get cheap counters without slowing every save.
        let retained_bytes = rg_std::MemorySize::memory_size(project);
        tracing::debug!(
            target: "rg_lsp_engine::memory",
            label,
            retained_bytes,
            retained = %format_bytes(retained_bytes),
            "analysis retained memory"
        );
    }

    /// Log project shape plus diagnostics produced by a newly completed def-map build.
    fn log_project_build(project: &Project, label: &'static str) {
        Self::log_project_snapshot(project, label);
        let summary = project.macro_expansion_limit_summary();
        if summary.is_empty() {
            return;
        }

        tracing::warn!(
            label,
            affected_crate_count = summary.affected_crate_count(),
            skipped_macro_call_count = summary.skipped_macro_call_count(),
            affected_crates = ?summary.listed_crates(),
            omitted_affected_crate_count = summary.omitted_crate_count(),
            "macro expansion was truncated after reaching the recursion limit; analysis may be incomplete; run rust-glancer analyze <path> for details"
        );
    }
}

#[cfg(test)]
mod tests;
