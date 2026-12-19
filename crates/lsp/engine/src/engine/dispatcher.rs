//! FIFO command routing for the single semantic execution lane.
//!
//! RPC tasks may enqueue work concurrently, but saved-project changes and semantic queries run one
//! at a time here. Query runs and input publication need exclusive access to the runtime. The
//! same lane also ensures that request borrows have ended before idle collection or shutdown.

use std::{
    num::NonZeroUsize,
    sync::{
        Arc,
        mpsc::{Receiver, RecvTimeoutError, Sender},
    },
    time::Duration,
};

use rg_lsp_proto::{InlayHintsConfig, ServiceNotification};

use crate::{
    engine::{
        QueuedEngineCommand,
        command::EngineCommand,
        project::ProjectCoordinator,
        query::{QueryContext, QueryRunner},
    },
    memory::MemoryControl,
    service::ServiceNotificationsSink,
};

/// Owns the engine lane and routes each command to its narrower subsystem.
///
/// `ProjectCoordinator` owns long-lived saved state. A `QueryRunner` is borrowed only for one
/// request, making it impossible for query helpers to outlive the command or retain a project
/// snapshot across the next mutation.
#[derive(Debug)]
pub(super) struct EngineDispatcher {
    project: ProjectCoordinator,
    memory_control: Arc<dyn MemoryControl>,
    // Apply presentation settings when answering queries, after project indexing.
    inlay_hints: InlayHintsConfig,
}

impl EngineDispatcher {
    pub(super) fn new(
        sender: Sender<QueuedEngineCommand>,
        memory_control: Arc<dyn MemoryControl>,
    ) -> Self {
        Self {
            project: ProjectCoordinator::new(sender, Arc::clone(&memory_control)),
            memory_control,
            inlay_hints: InlayHintsConfig::default(),
        }
    }

    fn query_runner(&mut self) -> QueryRunner<'_> {
        QueryRunner::new(&mut self.project, Arc::clone(&self.memory_control))
    }

    /// Drain commands until shutdown or until every sender has been dropped.
    ///
    /// Lifecycle commands mutate the coordinator directly. Analysis commands are wrapped in a
    /// `QueryContext`, then delegated to the shared query lifecycle before their response is sent.
    pub(super) fn run(
        mut self,
        receiver: Receiver<QueuedEngineCommand>,
        notifications: ServiceNotificationsSink,
    ) {
        tracing::debug!("LSP engine dispatcher started");

        // Requests in a burst can reuse results waiting for disk. Once the queue goes quiet,
        // write that batch and repack the project's source metadata.
        let mut needs_collection = false;
        loop {
            let queued = if needs_collection {
                match receiver.recv_timeout(Duration::from_secs(1)) {
                    Ok(queued) => queued,
                    Err(RecvTimeoutError::Timeout) => {
                        if let Ok(project) = self.project.saved_project() {
                            project.collect();
                        }
                        needs_collection = false;
                        continue;
                    }
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            } else {
                let Ok(queued) = receiver.recv() else { break };
                queued
            };
            needs_collection = true;
            let queue_elapsed = queued.enqueued_at.elapsed();
            let cancellation = queued.cancellation;
            let command = queued.command;
            // Keep the protocol-to-subsystem mapping explicit. Most arms are deliberately small:
            // they record request identity here and leave query/recovery policy to `QueryRunner`.
            match command {
                EngineCommand::Initialize {
                    root,
                    configuration,
                    inlay_hints,
                    respond_to,
                } => {
                    tracing::trace!(root = %root.display(), "engine command started: initialize");
                    self.inlay_hints = inlay_hints;
                    let _ = respond_to.send(self.project.initialize(root, configuration));
                }
                EngineCommand::RecoverStaleSource { path } => {
                    tracing::trace!(
                        path = %path.display(),
                        "engine command started: recover_stale_source"
                    );
                    if let Err(error) = self.project.recover_stale_source(path) {
                        tracing::warn!(
                            error = %format!("{error:#}"),
                            "background stale-source recovery failed"
                        );
                    }
                }
                EngineCommand::SavedProjectChanges {
                    changes,
                    respond_to,
                } => {
                    tracing::trace!(
                        change_count = changes.len(),
                        "engine command started: saved_project_changes"
                    );
                    let _ = respond_to.send(self.project.saved_project_changes(changes));
                }
                EngineCommand::GotoDefinition { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: goto_definition"
                    );
                    let context =
                        QueryContext::document("goto_definition", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.goto_definition(input, cancellation),
                    );
                }
                EngineCommand::GotoTypeDefinition { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: goto_type_definition"
                    );
                    let context = QueryContext::document(
                        "goto_type_definition",
                        queue_elapsed,
                        input.snapshot(),
                    );
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.goto_type_definition(input, cancellation),
                    );
                }
                EngineCommand::GotoImplementation { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: goto_implementation"
                    );
                    let context = QueryContext::document(
                        "goto_implementation",
                        queue_elapsed,
                        input.snapshot(),
                    );
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.goto_implementation(input, cancellation),
                    );
                }
                EngineCommand::References {
                    input,
                    include_declaration,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        include_declaration,
                        "engine command started: references"
                    );
                    let context =
                        QueryContext::document("references", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.references(input, include_declaration, cancellation)
                        },
                    );
                }
                EngineCommand::PrepareRename { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: prepare_rename"
                    );
                    let context =
                        QueryContext::document("prepare_rename", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.prepare_rename(input, cancellation),
                    );
                }
                EngineCommand::Rename {
                    input,
                    new_name,
                    versioned_document_edits,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        new_name = %new_name,
                        "engine command started: rename"
                    );
                    let context = QueryContext::document("rename", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.rename(input, new_name, versioned_document_edits, cancellation)
                        },
                    );
                }
                EngineCommand::DocumentHighlight { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: document_highlight"
                    );
                    let context = QueryContext::document(
                        "document_highlight",
                        queue_elapsed,
                        input.snapshot(),
                    );
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.document_highlight(input, cancellation),
                    );
                }
                EngineCommand::Hover { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: hover"
                    );
                    let context = QueryContext::document("hover", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.hover(input, cancellation),
                    );
                }
                EngineCommand::SignatureHelp {
                    input,
                    client_capabilities,
                    respond_to,
                } => {
                    let context =
                        QueryContext::document("signature_help", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.signature_help(input, client_capabilities, cancellation)
                        },
                    );
                }
                EngineCommand::CodeAction {
                    input,
                    request_context,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        start_line = input.range().start.line,
                        start_character = input.range().start.character,
                        end_line = input.range().end.line,
                        end_character = input.range().end.character,
                        "engine command started: code_action"
                    );
                    let context =
                        QueryContext::document("code_action", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.code_action(input, request_context, cancellation)
                        },
                    );
                }
                EngineCommand::Completion {
                    input,
                    client_capabilities,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        line = input.position().line,
                        character = input.position().character,
                        "engine command started: completion"
                    );
                    let context =
                        QueryContext::document("completion", queue_elapsed, input.snapshot());
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.completion(input, client_capabilities, cancellation)
                        },
                    );
                }
                EngineCommand::ResolveCompletionImport {
                    input,
                    import,
                    candidate,
                    respond_to,
                } => {
                    let context = QueryContext::document(
                        "resolve_completion_import",
                        queue_elapsed,
                        input.snapshot(),
                    );
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.resolve_completion_import(
                                input,
                                &import,
                                candidate.as_ref(),
                                cancellation,
                            )
                        },
                    );
                }
                EngineCommand::Formatting {
                    snapshot,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %snapshot.path().display(),
                        "engine command started: formatting"
                    );
                    let context =
                        QueryContext::target_document("formatting", queue_elapsed, &snapshot);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, _| runner.formatting(snapshot),
                    );
                }
                EngineCommand::Runnables {
                    snapshot,
                    position,
                    respond_to,
                } => {
                    let context = QueryContext::document("runnables", queue_elapsed, &snapshot);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.runnables(snapshot, position, cancellation),
                    );
                }
                EngineCommand::DocumentSymbol {
                    snapshot,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %snapshot.document().path().display(),
                        "engine command started: document_symbol"
                    );
                    let context =
                        QueryContext::document("document_symbol", queue_elapsed, &snapshot);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, _| runner.document_symbol(snapshot),
                    );
                }
                EngineCommand::FoldingRange {
                    snapshot,
                    client_capabilities,
                    respond_to,
                } => {
                    tracing::trace!(
                        path = %snapshot.path().display(),
                        "engine command started: folding_range"
                    );
                    let context =
                        QueryContext::target_document("folding_range", queue_elapsed, &snapshot);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, _| runner.folding_range(snapshot, client_capabilities),
                    );
                }
                EngineCommand::SemanticTokens {
                    snapshot,
                    range,
                    respond_to,
                } => {
                    let context =
                        QueryContext::document("semantic_tokens", queue_elapsed, &snapshot);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.semantic_tokens(snapshot, range, cancellation)
                        },
                    );
                }
                EngineCommand::InlayHint { input, respond_to } => {
                    tracing::trace!(
                        path = %input.document().path().display(),
                        start_line = input.range().start.line,
                        start_character = input.range().start.character,
                        end_line = input.range().end.line,
                        end_character = input.range().end.character,
                        "engine command started: inlay_hint"
                    );
                    let context =
                        QueryContext::document("inlay_hint", queue_elapsed, input.snapshot());
                    // Clients use zero to disable shortening; analysis uses `None` for that.
                    let max_length =
                        NonZeroUsize::new(self.inlay_hints.max_length).map(NonZeroUsize::get);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| runner.inlay_hint(input, max_length, cancellation),
                    );
                }
                EngineCommand::WorkspaceSymbol {
                    snapshot,
                    query,
                    respond_to,
                } => {
                    tracing::trace!(query = %query, "engine command started: workspace_symbol");
                    let context =
                        QueryContext::editor("workspace_symbol", queue_elapsed, &snapshot, None);
                    self.query_runner().respond_to_query(
                        context,
                        respond_to,
                        cancellation,
                        |runner, cancellation| {
                            runner.workspace_symbol(&snapshot, &query, cancellation)
                        },
                    );
                }
                EngineCommand::InvalidateEditorSnapshot {
                    revision,
                    respond_to,
                } => {
                    let _ = respond_to.send(self.project.invalidate_editor_snapshot(revision));
                }
                EngineCommand::ReindexWorkspace { respond_to } => {
                    tracing::trace!("engine command started: reindex_workspace");
                    let _ = respond_to.send(self.project.reindex_workspace());
                }
                EngineCommand::Shutdown(respond_to) => {
                    tracing::info!("shutting down LSP engine dispatcher");
                    // Earlier commands have drained on this lane. Drop the database (including
                    // its storage lock) before the caller is allowed to restart the engine.
                    drop(self);
                    let _ = respond_to.send(Ok(()));
                    return;
                }
            }

            // A query can be the first operation to read a file used in a function body.
            // Flush after every command, including queries whose caller cancelled them.
            let files = self.project.take_observed_files();
            if !files.is_empty() {
                notifications.send(ServiceNotification::WatchFiles(files));
            }
        }

        tracing::debug!("LSP engine dispatcher stopped");
    }
}
