//! Assembly of the editor-facing LSP transport.
//!
//! The wrapper order here is part of the document model. `LspService` builds ordinary async method
//! handlers, while the outer `EditorIngress` sees every decoded request in wire order and applies
//! editor messages to stored state before those futures can be polled concurrently.
//!
//! Both sides share the editor, inlay refresher, and recent-save tracker. The completion scheduler
//! stays at ingress. A completion handler receives the captured request capability, not a second
//! scheduler handle.

use futures::future::BoxFuture;
use tower_lsp_server::{
    Client, ClientSocket, LspService, Server,
    gen_lsp_types::{LspNotificationMethod as Notify, LspRequestMethod as Request},
};

use crate::{
    backend::{Backend, HoverServer},
    completion_scheduler::CompletionScheduler,
    ingress::{EditorIngress, EditorStateHandle},
    inlay_refresher::InlayRefresher,
    recent_editor_saves::RecentEditorSaves,
};

/// Serves the LSP protocol over this process' stdin/stdout streams.
///
/// Runtime and tracing setup stay in the executable. This crate owns the LSP transport shape and
/// engine orchestration, but not process-wide application initialization.
/// Boxing the future here keeps the transport's concrete types inside this crate.
pub fn serve_stdio() -> BoxFuture<'static, anyhow::Result<()>> {
    Box::pin(async {
        let stdin = tokio::io::stdin();
        let stdout = tokio::io::stdout();
        let inlay_refresher = InlayRefresher::default();
        let recent_editor_saves = RecentEditorSaves::default();
        let editor = EditorStateHandle::default();
        let completion_scheduler = CompletionScheduler::default();

        // First build the normal LSP handler service around the shared boundary owners.
        let (service, socket) = build_service({
            let recent_editor_saves = recent_editor_saves.clone();
            let editor = editor.clone();
            let inlay_refresher = inlay_refresher.clone();
            move |client| {
                inlay_refresher.bind(client.clone());
                Backend::new(client, recent_editor_saves, editor, inlay_refresher)
            }
        });

        // Keep ordered ingress outside `LspService`: its `Service::call` must run before the server
        // places the handler future into its concurrently-polled request set.
        let service = EditorIngress::new(
            service,
            editor,
            inlay_refresher,
            recent_editor_saves,
            completion_scheduler,
        );

        Server::new(stdin, stdout, socket).serve(service).await;
        tracing::info!("rust-glancer LSP stdio transport closed");

        Ok(())
    })
}

/// Register the implemented methods once. Tower keeps the first handler for a method, so
/// installing all its defaults would silently discard the extended hover handler.
pub(crate) fn build_service<S: HoverServer>(
    init: impl FnOnce(Client) -> S,
) -> (LspService<S>, ClientSocket) {
    LspService::build_with_lifecycle_methods(init)
        .custom_method(Notify::TextDocumentDidOpen.as_str(), S::did_open)
        .custom_method(Notify::TextDocumentDidChange.as_str(), S::did_change)
        .custom_method(Notify::TextDocumentDidSave.as_str(), S::did_save)
        .custom_method(Notify::TextDocumentDidClose.as_str(), S::did_close)
        .custom_method(
            Notify::WorkspaceDidChangeWatchedFiles.as_str(),
            S::did_change_watched_files,
        )
        .custom_method(Request::TextDocumentDefinition.as_str(), S::goto_definition)
        .custom_method(
            Request::TextDocumentTypeDefinition.as_str(),
            S::goto_type_definition,
        )
        .custom_method(
            Request::TextDocumentImplementation.as_str(),
            S::goto_implementation,
        )
        .custom_method(Request::TextDocumentReferences.as_str(), S::references)
        .custom_method(
            Request::TextDocumentPrepareRename.as_str(),
            S::prepare_rename,
        )
        .custom_method(Request::TextDocumentRename.as_str(), S::rename)
        .custom_method(
            Request::TextDocumentDocumentHighlight.as_str(),
            S::document_highlight,
        )
        .custom_method(Request::TextDocumentHover.as_str(), S::hover_with_actions)
        .custom_method(
            Request::TextDocumentSignatureHelp.as_str(),
            S::signature_help,
        )
        .custom_method(Request::TextDocumentCodeAction.as_str(), S::code_action)
        .custom_method(Request::TextDocumentCompletion.as_str(), S::completion)
        .custom_method(
            Request::CompletionItemResolve.as_str(),
            S::completion_resolve,
        )
        .custom_method(Request::TextDocumentFormatting.as_str(), S::formatting)
        .custom_method(
            Request::TextDocumentDocumentSymbol.as_str(),
            S::document_symbol,
        )
        .custom_method(Request::TextDocumentFoldingRange.as_str(), S::folding_range)
        .custom_method(Request::TextDocumentInlayHint.as_str(), S::inlay_hint)
        .custom_method(
            Request::TextDocumentSemanticTokensFull.as_str(),
            S::semantic_tokens_full,
        )
        .custom_method(
            Request::TextDocumentSemanticTokensRange.as_str(),
            S::semantic_tokens_range,
        )
        .custom_method(Request::WorkspaceSymbol.as_str(), S::symbol)
        .custom_method(
            Request::WorkspaceExecuteCommand.as_str(),
            S::execute_command,
        )
        .finish()
}
