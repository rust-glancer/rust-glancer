//! Server-side filesystem watcher for saved project inputs.
//!
//! The analysis engine intentionally treats saved-file notifications as its filesystem coherence
//! boundary. This watcher owns that boundary for external edits, so editor-specific watcher
//! behavior cannot leave the saved project behind disk.
//!
//! A relevant native event first publishes updating status for every affected ready engine. The
//! watcher then waits for the whole edit burst to become quiet and compares its filesystem
//! snapshot. The registry captures each existing Rust source once and sends one coalesced
//! saved-project update. That update stays live through the quiet wait and engine rebuild, so the
//! editor does not show `Ready` before the replacement finishes.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Component, Path},
    time::{Duration, Instant},
};

use anyhow::Context as _;
use ignore::WalkBuilder;
use notify_debouncer_full::{
    DebounceEventResult, Debouncer, NoCache,
    notify::{
        Config as NotifyConfig, EventKind, RecommendedWatcher, RecursiveMode,
        event::{AccessKind, AccessMode},
    },
};
use rg_lsp_proto::{FileIdentity, is_rust_or_cargo_file};
use rg_std::NormalizedPathBuf;
use tokio::{sync::mpsc, task::JoinHandle};

use crate::{engine_registry::EngineRegistry, recent_editor_saves::RecentEditorSaves};

mod dependencies;

pub(crate) use self::dependencies::FileDependencies;

const WATCH_DEBOUNCE: Duration = Duration::from_millis(300);
// The notify debouncer expires paths independently, so a large checkout can produce a stream of
// batches one tick apart. Wait for a global quiet period before asking the engine to rebuild.
const WATCH_SETTLE: Duration = Duration::from_millis(600);

type ProjectDebouncer = Debouncer<RecommendedWatcher, NoCache>;

/// Keeps native filesystem watching alive for the lifetime of the LSP server.
#[derive(Debug)]
pub(crate) struct ProjectWatcher {
    _workspaces: Vec<WorkspaceWatcher>,
}

impl ProjectWatcher {
    /// Starts every watcher the host accepts and leaves rejected roots usable without native
    /// external-change tracking. Editor saves remain an independent coherence boundary.
    pub(crate) fn spawn(
        workspace_roots: Vec<NormalizedPathBuf>,
        registry: EngineRegistry,
        recent_editor_saves: RecentEditorSaves,
    ) -> Self {
        let mut workspaces = Vec::new();

        for root in workspace_roots {
            let workspace = WorkspaceWatcher::spawn(
                root.clone(),
                registry.clone(),
                recent_editor_saves.clone(),
            )
            .with_context(|| {
                format!(
                    "while attempting to start saved-project watcher for {}",
                    root.display()
                )
            });

            match workspace {
                Ok(workspace) => workspaces.push(workspace),
                Err(error) => {
                    // A native watcher is an optimization over the editor's saved-file boundary.
                    // Keep the workspace usable when a filesystem backend rejects this root.
                    tracing::warn!(
                        root = %root.display(),
                        error = %error,
                        "workspace could not be watched; external changes for this root require an editor save or server restart"
                    );
                }
            }
        }

        Self {
            _workspaces: workspaces,
        }
    }
}

/// One native watcher, filesystem snapshot, and async forwarder for an editor workspace folder.
#[derive(Debug)]
struct WorkspaceWatcher {
    _root: NormalizedPathBuf,
    _debouncer: ProjectDebouncer,
    _forwarder: JoinHandle<()>,
}

impl WorkspaceWatcher {
    fn spawn(
        root: NormalizedPathBuf,
        registry: EngineRegistry,
        recent_editor_saves: RecentEditorSaves,
    ) -> anyhow::Result<Self> {
        let (sender, mut receiver) = mpsc::unbounded_channel::<DebounceEventResult>();
        let callback_root = root.clone();
        let dependencies = registry.dependencies.clone();

        let debouncer = Self::watch(&root, move |result| {
            let Some(result) = Self::project_result(&callback_root, &dependencies, result) else {
                return;
            };
            if sender.send(result).is_err() {
                tracing::trace!(
                    root = %callback_root.display(),
                    "project watcher event dropped because receiver is gone"
                );
            }
        })?;

        let forwarder_root = root.clone();
        let mut snapshot = ProjectPathSnapshot::scan(&forwarder_root);
        let forwarder = tokio::spawn(async move {
            while let Some(result) = receiver.recv().await {
                // The first relevant native event means the saved project may already disagree
                // with disk. Publish that fact before waiting for the checkout/write burst to
                // settle, so interactive requests do not queue behind a rebuild that has not yet
                // been submitted.
                let changes = registry
                    .begin_external_project_changes(&forwarder_root)
                    .await;
                tracing::debug!(root = %forwarder_root.display(), "waiting for watched project changes to settle");
                let results = Self::collect_settled_results(result, &mut receiver).await;
                Self::forward_watcher_results(
                    &mut snapshot,
                    &forwarder_root,
                    &registry,
                    &recent_editor_saves,
                    results,
                    changes,
                )
                .await;
            }
        });

        Ok(Self {
            _root: root,
            _debouncer: debouncer,
            _forwarder: forwarder,
        })
    }

    fn watch(
        root: &NormalizedPathBuf,
        callback: impl FnMut(DebounceEventResult) + Send + 'static,
    ) -> anyhow::Result<ProjectDebouncer> {
        let mut debouncer = notify_debouncer_full::new_debouncer_opt(
            WATCH_DEBOUNCE,
            Some(WATCH_DEBOUNCE),
            callback,
            NoCache::new(),
            NotifyConfig::default().with_follow_symlinks(false),
        )
        .context("while attempting to create project filesystem watcher")?;

        debouncer
            .watch(root.as_path(), RecursiveMode::Recursive)
            .with_context(|| {
                format!(
                    "while attempting to watch workspace root {}",
                    root.display()
                )
            })?;
        tracing::debug!(
            root = %root.display(),
            debounce_ms = WATCH_DEBOUNCE.as_millis(),
            "watching workspace root for saved project changes"
        );
        Ok(debouncer)
    }

    fn project_result(
        root: &NormalizedPathBuf,
        dependencies: &FileDependencies,
        result: DebounceEventResult,
    ) -> Option<DebounceEventResult> {
        match result {
            Ok(mut events) => {
                // Filter before the async queue so target-directory churn cannot keep extending
                // the workspace settle window. Rescan events have no useful paths and must always
                // reach the snapshot recovery path.
                events.retain(|event| {
                    if event.need_rescan() {
                        return true;
                    }

                    // Linux inotify reports opening and reading a file as watcher events. Those
                    // accesses are especially common while rust-glancer indexes its own workspace,
                    // but they cannot make the saved project stale. Only an explicit
                    // close-after-write remains useful as a mutation signal; normal modify events
                    // cover backends that do not report the close mode.
                    let may_change_saved_input = match event.event.kind {
                        EventKind::Access(AccessKind::Close(AccessMode::Write)) => true,
                        EventKind::Access(_) => false,
                        _ => true,
                    };
                    may_change_saved_input
                        && event.event.paths.iter().any(|path| {
                            Self::included_path(root.as_path(), path)
                                && (is_rust_or_cargo_file(path)
                                    || dependencies.contains_or_parent(path))
                        })
                });
                (!events.is_empty()).then_some(Ok(events))
            }
            Err(errors) => Some(Err(errors)),
        }
    }

    async fn collect_settled_results(
        first: DebounceEventResult,
        receiver: &mut mpsc::UnboundedReceiver<DebounceEventResult>,
    ) -> Vec<DebounceEventResult> {
        let mut results = vec![first];

        // Reset the wait after every result. This turns notify's per-path debounce stream into one
        // workspace-level update after a checkout or agent write burst has settled.
        loop {
            match tokio::time::timeout(WATCH_SETTLE, receiver.recv()).await {
                Ok(Some(result)) => results.push(result),
                Ok(None) | Err(_) => return results,
            }
        }
    }

    /// Turn one settled native-event burst into a saved-project update.
    ///
    /// This always returns `changes` to the registry, even when every path was an editor save or
    /// disappeared during the burst. That lets unmatched early project updates end as
    /// cancellations instead of leaving the workspace permanently `Indexing`.
    #[tracing::instrument(level = "trace", skip_all, fields(root = %root.display()))]
    async fn forward_watcher_results(
        snapshot: &mut ProjectPathSnapshot,
        root: &NormalizedPathBuf,
        registry: &EngineRegistry,
        recent_editor_saves: &RecentEditorSaves,
        results: Vec<DebounceEventResult>,
        changes: crate::engine_registry::ExternalProjectChanges,
    ) {
        let paths =
            Self::changed_paths_for_results(snapshot, root, &registry.dependencies, results);
        let path_count_before_save_filter = paths.len();
        let paths = recent_editor_saves.saves_to_process(paths);

        if paths.is_empty() {
            tracing::trace!(
                paths_before_save_filter = path_count_before_save_filter,
                forwarded_paths = 0usize,
                "server-side watched project changes filtered out"
            );
        } else {
            tracing::debug!(
                paths_before_save_filter = path_count_before_save_filter,
                forwarded_paths = paths.len(),
                "forwarding server-side watched project changes"
            );
        }

        registry
            .finish_external_project_changes(paths, changes)
            .await;
    }

    fn changed_paths_for_results(
        snapshot: &mut ProjectPathSnapshot,
        root: &NormalizedPathBuf,
        dependencies: &FileDependencies,
        results: Vec<DebounceEventResult>,
    ) -> Vec<NormalizedPathBuf> {
        let batch_count = results.len();
        let mut events = Vec::new();
        let mut errors = Vec::new();

        for result in results {
            match result {
                Ok(mut batch_events) => events.append(&mut batch_events),
                Err(mut batch_errors) => errors.append(&mut batch_errors),
            }
        }

        let event_count = events.len();
        let raw_path_count = events
            .iter()
            .map(|event| event.event.paths.len())
            .sum::<usize>();
        let need_rescan = !errors.is_empty() || events.iter().any(|event| event.need_rescan());

        if need_rescan {
            if events.iter().any(|event| event.need_rescan()) {
                tracing::warn!(
                    batches = batch_count,
                    events = event_count,
                    raw_paths = raw_path_count,
                    "project watcher requested rescan after missed events"
                );
            }
            for error in &errors {
                tracing::warn!(
                    error = %error,
                    "project watcher reported an error; rescanning workspace root"
                );
            }

            let mut paths = snapshot.changed_paths_after_rescan(root);
            dependencies.refresh(root.as_path(), &mut paths);
            tracing::debug!(
                root = %root.display(),
                batches = batch_count,
                events = event_count,
                errors = errors.len(),
                raw_paths = raw_path_count,
                relevant_paths = paths.len(),
                need_rescan = true,
                "processed settled project watcher results"
            );
            return paths.into_iter().collect();
        }

        let mut paths = BTreeSet::new();
        for path in events.iter().flat_map(|event| &event.event.paths) {
            // Rename events can contain a second path outside the workspace.
            if !Self::included_path(root.as_path(), path) {
                continue;
            }
            if is_rust_or_cargo_file(path) {
                if let Ok(path) = NormalizedPathBuf::from_absolute(path)
                    && Self::included_path(root.as_path(), path.as_path())
                    && snapshot.refresh_path(&path)
                {
                    paths.insert(path);
                }
            } else {
                dependencies.refresh(path, &mut paths);
            }
        }
        tracing::debug!(
            root = %root.display(),
            batches = batch_count,
            events = event_count,
            raw_paths = raw_path_count,
            relevant_paths = paths.len(),
            need_rescan = false,
            "processed settled project watcher results"
        );
        paths.into_iter().collect()
    }

    fn included_path(root: &Path, path: &Path) -> bool {
        // Ignore directory names only inside the watched workspace. The workspace itself may live
        // below an unrelated `target`, `.git`, or dependency directory on the host filesystem.
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        !relative.components().any(|component| {
            let Component::Normal(name) = component else {
                return false;
            };
            matches!(
                name.to_str(),
                Some(".git" | "target" | "node_modules" | ".direnv")
            )
        })
    }
}

#[derive(Debug)]
struct ProjectPathSnapshot {
    identities: BTreeMap<NormalizedPathBuf, FileIdentity>,
}

impl ProjectPathSnapshot {
    /// Tracks just enough disk state to suppress watcher startup noise and full-rescan false
    /// positives. The engine remains the source of analysis truth; this snapshot only decides
    /// whether a watcher batch describes a real saved-input change. Metadata is intentionally
    /// enough here: a false positive only costs a small reindex, while hashing every file would
    /// make watcher rescans scale with source size.
    fn scan(root: &NormalizedPathBuf) -> Self {
        let started = Instant::now();
        let mut files_seen = 0usize;
        let mut identities = BTreeMap::new();
        let mut builder = WalkBuilder::new(root.as_path());
        let filter_root = root.to_path_buf();
        builder
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .filter_entry(move |entry| WorkspaceWatcher::included_path(&filter_root, entry.path()));

        for entry in builder.build() {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::debug!(
                        error = %error,
                        "failed to scan watched workspace root entry"
                    );
                    continue;
                }
            };

            let path = entry.path();
            if !entry
                .file_type()
                .is_some_and(|file_type| file_type.is_file())
            {
                continue;
            }
            files_seen += 1;

            if !is_rust_or_cargo_file(path) {
                continue;
            }
            let Ok(path) = NormalizedPathBuf::from_absolute(path) else {
                continue;
            };
            let Some(identity) = FileIdentity::read(path.as_path()) else {
                continue;
            };
            identities.insert(path, identity);
        }

        tracing::debug!(
            files_seen,
            project_files_seen = identities.len(),
            elapsed_ms = started.elapsed().as_millis(),
            "snapshotted watched workspace project paths"
        );
        Self { identities }
    }

    fn changed_paths_after_rescan(
        &mut self,
        root: &NormalizedPathBuf,
    ) -> BTreeSet<NormalizedPathBuf> {
        let next = Self::scan(root);
        let mut changed = BTreeSet::new();

        for (path, identity) in &next.identities {
            if self.identities.get(path) != Some(identity) {
                changed.insert(path.clone());
            }
        }
        for path in self.identities.keys() {
            if !next.identities.contains_key(path) {
                changed.insert(path.clone());
            }
        }

        self.identities = next.identities;
        changed
    }

    fn refresh_path(&mut self, path: &NormalizedPathBuf) -> bool {
        match FileIdentity::read(path.as_path()) {
            Some(identity) => {
                let changed = self.identities.get(path) != Some(&identity);
                self.identities.insert(path.clone(), identity);
                changed
            }
            None => self.identities.remove(path).is_some(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{path::PathBuf, time::Instant};

    use notify_debouncer_full::{
        DebouncedEvent,
        notify::{
            Event, EventKind,
            event::{AccessKind, AccessMode, DataChange, Flag, ModifyKind},
        },
    };
    use rg_lsp_proto::ObservedFile;
    use test_fixture::fixture_crate;

    use super::*;
    use crate::engine_registry::routing::{EngineId, EngineRouting, WorkspaceEngineRoute};

    #[cfg(target_os = "linux")]
    #[test]
    fn watcher_does_not_follow_symlinked_directories() {
        use std::{io::ErrorKind, os::unix::fs::MetadataExt as _};

        let fixture = fixture_crate(
            r#"
            //- /root/src/lib.rs
            pub struct Local;

            //- /external/nested/lib.rs
            pub struct External;
            "#,
        );
        let root = NormalizedPathBuf::from_absolute(fixture.path("root"))
            .expect("watcher fixture root should normalize");
        let external = fixture.path("external");
        let nested = fixture.path("external/nested");
        std::os::unix::fs::symlink(&external, root.as_path().join("linked"))
            .expect("fixture symlink should be created");
        let _debouncer =
            WorkspaceWatcher::watch(&root, |_| {}).expect("fixture workspace should be watched");

        // watch() registers the recursive watches before returning.
        let mut watches = BTreeSet::new();
        for entry in std::fs::read_dir("/proc/self/fdinfo")
            .expect("process descriptor info should be readable")
        {
            let entry = entry.expect("descriptor entry should be readable");
            let info = match std::fs::read_to_string(entry.path()) {
                Ok(info) => info,
                Err(error) if error.kind() == ErrorKind::NotFound => continue,
                Err(error) => panic!("failed to read descriptor info: {error}"),
            };
            for line in info.lines().filter(|line| line.starts_with("inotify wd:")) {
                let mut sdev = None;
                let mut ino = None;
                for field in line.split_whitespace() {
                    let Some((key, value)) = field.split_once(':') else {
                        continue;
                    };
                    let slot = match key {
                        "sdev" => &mut sdev,
                        "ino" => &mut ino,
                        _ => continue,
                    };
                    *slot = Some(
                        u64::from_str_radix(value, 16)
                            .expect("inotify watch device and inode should be hexadecimal"),
                    );
                }
                watches.insert((
                    sdev.expect("inotify watch should have a device"),
                    ino.expect("inotify watch should have an inode"),
                ));
            }
        }

        let inode = |path: &Path| {
            std::fs::metadata(path)
                .expect("watcher fixture directory should have metadata")
                .ino()
        };
        let root_ino = inode(root.as_path());
        let source_ino = inode(&root.as_path().join("src"));
        // fdinfo prints the kernel's device encoding, so take the device from the fixture's own
        // watches instead of converting `st_dev`.
        let devices = watches
            .iter()
            .filter(|&&(sdev, ino)| ino == root_ino && watches.contains(&(sdev, source_ino)))
            .map(|&(sdev, _)| sdev)
            .collect::<Vec<_>>();
        let [sdev] = devices[..] else {
            panic!("expected exactly one device watching the fixture root, got {devices:?}");
        };
        let external_ino = inode(&external);
        let nested_ino = inode(&nested);
        assert!(
            !watches.contains(&(sdev, external_ino)),
            "symlink destination should not have an inotify watch"
        );
        assert!(
            !watches.contains(&(sdev, nested_ino)),
            "nested symlink destination should not have an inotify watch"
        );
    }

    #[test]
    fn watcher_ingress_scopes_ignored_directories_to_workspace_root() {
        let root =
            NormalizedPathBuf::from_absolute(std::env::temp_dir().join("checkout/target/project"))
                .expect("watcher test root should normalize");
        let target_source = root.as_path().join("target/debug/build/generated.rs");
        let notes = root.as_path().join("notes.md");

        assert!(
            WorkspaceWatcher::project_result(
                &root,
                &FileDependencies::default(),
                Ok(vec![
                    changed_event(target_source.clone()),
                    changed_event(notes),
                ])
            )
            .is_none(),
            "target and non-project churn should not enter the async watcher queue"
        );

        let project_source = root.as_path().join("src/lib.rs");
        let Some(Ok(events)) = WorkspaceWatcher::project_result(
            &root,
            &FileDependencies::default(),
            Ok(vec![
                changed_event(target_source),
                changed_event(project_source.clone()),
            ]),
        ) else {
            panic!("a project input below an ancestor named target should remain watched");
        };
        assert_eq!(
            events
                .iter()
                .flat_map(|event| event.event.paths.iter())
                .collect::<Vec<_>>(),
            vec![&project_source],
            "ignored directories should apply only below the workspace root"
        );
    }

    #[test]
    fn watcher_ingress_drops_read_only_project_accesses() {
        let root = NormalizedPathBuf::from_absolute(std::env::temp_dir().join("workspace"))
            .expect("watcher test root should normalize");
        let source = root.as_path().join("src/lib.rs");

        for kind in [
            EventKind::Access(AccessKind::Read),
            EventKind::Access(AccessKind::Open(AccessMode::Any)),
            EventKind::Access(AccessKind::Close(AccessMode::Read)),
            EventKind::Access(AccessKind::Close(AccessMode::Any)),
        ] {
            assert!(
                WorkspaceWatcher::project_result(
                    &root,
                    &FileDependencies::default(),
                    Ok(vec![watcher_event(source.clone(), kind,)]),
                )
                .is_none(),
                "read-only access event {kind:?} should not enter the async watcher queue",
            );
        }

        for kind in [
            EventKind::Modify(ModifyKind::Data(DataChange::Any)),
            EventKind::Access(AccessKind::Close(AccessMode::Write)),
        ] {
            assert!(
                WorkspaceWatcher::project_result(
                    &root,
                    &FileDependencies::default(),
                    Ok(vec![watcher_event(source.clone(), kind,)]),
                )
                .is_some(),
                "saved-input mutation event {kind:?} should enter the async watcher queue",
            );
        }
    }

    struct WatcherFixture {
        root: NormalizedPathBuf,
        routing: EngineRouting,
        dependencies: FileDependencies,
        snapshot: ProjectPathSnapshot,
    }

    impl WatcherFixture {
        fn new(root: PathBuf) -> Self {
            let root = NormalizedPathBuf::from_absolute(root).unwrap();
            let mut routing = EngineRouting::default();
            routing.set_workspace_folders([root.clone()]);
            Self {
                dependencies: FileDependencies::new(std::slice::from_ref(&root)),
                snapshot: ProjectPathSnapshot::scan(&root),
                routing,
                root,
            }
        }

        fn path(&self, relative: &str) -> NormalizedPathBuf {
            NormalizedPathBuf::resolve_from(&self.root, relative).unwrap()
        }

        fn add_engine(&mut self, dir: &str) -> EngineId {
            let Some(WorkspaceEngineRoute::Spawn { new_id, .. }) =
                self.routing.route_workspace_root(self.path(dir))
            else {
                panic!("new engine root");
            };
            new_id
        }

        fn accepts(&self, path: &NormalizedPathBuf) -> bool {
            WorkspaceWatcher::project_result(
                &self.root,
                &self.dependencies,
                Ok(vec![changed_event(path.to_path_buf())]),
            )
            .is_some()
        }

        fn changed(&mut self, events: Vec<DebouncedEvent>) -> Vec<NormalizedPathBuf> {
            let result =
                WorkspaceWatcher::project_result(&self.root, &self.dependencies, Ok(events))
                    .expect("observed input changed");
            WorkspaceWatcher::changed_paths_for_results(
                &mut self.snapshot,
                &self.root,
                &self.dependencies,
                vec![result],
            )
        }
    }

    #[test]
    fn watcher_tracks_only_the_files_an_engine_observed() {
        let fixture = fixture_crate(
            r#"
            //- /src/syntax.txt
            word = { ANY }
            "#,
        );
        let mut watcher = WatcherFixture::new(fixture.path(""));
        let grammar = watcher.path("src/syntax.txt");
        let preferred = watcher.path("syntax.txt");
        assert!(!watcher.accepts(&grammar));

        // A higher-priority file appeared while the first engine was indexing.
        let first = watcher.add_engine("first");
        let files = vec![
            ObservedFile::capture(preferred.as_path()),
            ObservedFile::capture(grammar.as_path()),
            ObservedFile::capture(watcher.path("target/out.txt").as_path()),
        ];
        std::fs::write(&preferred, "name = { ANY }").unwrap();
        let changes = watcher.dependencies.register(first, files);
        assert_eq!(changes, std::slice::from_ref(&preferred));
        let second = watcher.add_engine("second");
        watcher
            .dependencies
            .register(second, vec![ObservedFile::capture(grammar.as_path())]);
        assert_eq!(
            watcher.dependencies.owners(grammar.as_path()),
            [first, second]
        );
        for unrelated in ["src/other.txt", "other.pest", "query.sql", "target/out.txt"] {
            assert!(!watcher.accepts(&watcher.path(unrelated)), "{unrelated}");
        }

        std::fs::remove_file(&preferred).unwrap();
        std::fs::write(&grammar, "word = { ASCII_DIGIT }").unwrap();
        let paths = watcher.changed(vec![
            changed_event(grammar.to_path_buf()),
            changed_event(preferred.to_path_buf()),
        ]);
        assert_eq!(paths, [grammar.clone(), preferred]);

        watcher.dependencies.remove_engine(first);
        assert_eq!(watcher.dependencies.owners(grammar.as_path()), [second]);
        assert!(watcher.accepts(&grammar));
        watcher.dependencies.remove_engine(second);
        assert!(!watcher.accepts(&grammar));
    }

    #[test]
    fn watcher_follows_ignored_cache_entries_across_directory_replacement_and_rescan() {
        let fixture = fixture_crate(
            r#"
            //- /.ignore
            .sqlx/
            //- /.sqlx/query-example.json
            {}
            //- /queries/account
            SELECT id FROM account
            "#,
        );
        let mut watcher = WatcherFixture::new(fixture.path(""));
        let cache = watcher.path(".sqlx/query-example.json");
        let sql = watcher.path("queries/account");
        let member_cache = watcher.path("member/.sqlx/query-example.json");
        let engine = watcher.add_engine("");
        watcher.dependencies.register(
            engine,
            vec![
                ObservedFile::capture(cache.as_path()),
                ObservedFile::capture(sql.as_path()),
                ObservedFile::capture(member_cache.as_path()),
            ],
        );

        std::fs::rename(watcher.path(".sqlx"), watcher.path("old-cache")).unwrap();
        std::fs::create_dir_all(watcher.path("member/.sqlx")).unwrap();
        std::fs::write(&member_cache, "{}").unwrap();
        std::fs::write(&sql, "SELECT id, name FROM account").unwrap();
        assert_eq!(
            watcher.changed(vec![
                changed_event(watcher.path(".sqlx").into_path_buf()),
                changed_event(watcher.path("member/.sqlx").into_path_buf()),
                changed_event(sql.to_path_buf()),
            ]),
            [cache, member_cache.clone(), sql]
        );

        std::fs::remove_file(&member_cache).unwrap();
        let rescan = DebouncedEvent::new(
            Event::new(EventKind::Other).set_flag(Flag::Rescan),
            Instant::now(),
        );
        assert_eq!(watcher.changed(vec![rescan]), [member_cache]);
    }

    #[tokio::test]
    async fn settled_results_merge_ready_watcher_backlog() {
        let fixture = fixture_crate(
            r#"
            //- /Cargo.toml
            [package]
            name = "watcher_batch_fixture"
            version = "0.1.0"
            edition = "2024"

            //- /src/account.rs
            pub struct Account;

            //- /src/user.rs
            pub struct User;
            "#,
        );
        let root = NormalizedPathBuf::from_absolute(fixture.path(""))
            .expect("watcher fixture root should normalize");
        let account = root.as_path().join("src/account.rs");
        let user = root.as_path().join("src/user.rs");
        let mut snapshot = ProjectPathSnapshot::scan(&root);

        std::fs::write(&account, "pub struct SavedAccount;\n")
            .expect("account fixture should be writable");
        std::fs::write(&user, "pub struct SavedUser;\n").expect("user fixture should be writable");

        let (sender, mut receiver) = mpsc::unbounded_channel();
        sender
            .send(Ok(vec![changed_event(account.clone())]))
            .expect("first watcher result should queue");
        sender
            .send(Ok(vec![changed_event(user.clone())]))
            .expect("second watcher result should queue");
        drop(sender);

        let first = receiver
            .recv()
            .await
            .expect("first watcher result should be available");
        let results = WorkspaceWatcher::collect_settled_results(first, &mut receiver).await;
        let paths = WorkspaceWatcher::changed_paths_for_results(
            &mut snapshot,
            &root,
            &FileDependencies::default(),
            results,
        );
        let account =
            NormalizedPathBuf::from_absolute(account).expect("account fixture should normalize");
        let user = NormalizedPathBuf::from_absolute(user).expect("user fixture should normalize");

        assert_eq!(
            paths,
            vec![account, user],
            "ready debounce results should become one project update"
        );
    }

    fn changed_event(path: PathBuf) -> DebouncedEvent {
        watcher_event(path, EventKind::Modify(ModifyKind::Data(DataChange::Any)))
    }

    fn watcher_event(path: PathBuf, kind: EventKind) -> DebouncedEvent {
        DebouncedEvent::new(Event::new(kind).add_path(path), Instant::now())
    }
}
