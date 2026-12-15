//! Editor query behavior that depends on the LSP transport, ordered ingress, and engine scheduling.
//!
//! The scenarios come first. `EditorLspFixture` below keeps their protocol setup and timing
//! control out of the test logic.

use std::{path::PathBuf, sync::Arc, time::Duration};

use futures::StreamExt as _;
use rg_lsp_proto::{
    CodeActionRequestContext, CompletionCandidate, CompletionClientCapabilities, CompletionImport,
    CompletionImportCandidate, CompletionImportData, CompletionResult, DocumentPositionSnapshot,
    DocumentRangeSnapshot, DocumentSnapshot, EditorDocumentSnapshot, EditorSnapshot, EngineConfig,
    EngineResult, EngineService, EngineServiceClient, FoldingClientCapabilities, HoverNavigation,
    HoverResult, OpenDocumentsRevision, ProjectInitialization, QueryError, QueryScope, QueryValue,
    SaveProposal, SavedProjectChanges, SignatureHelpClientCapabilities, path_to_file_uri,
};
use rg_std::NormalizedPathBuf;
use tarpc::{
    client::Config as TarpcClientConfig,
    context,
    server::{BaseChannel, Channel as _},
};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader, DuplexStream},
    sync::{Notify, mpsc, oneshot},
    task::JoinHandle,
};
use tower_lsp_server::{
    LanguageServer, Server,
    gen_lsp_types::{
        CodeAction, CompletionItem, CompletionItemKind, CompletionItemTextEdit, CompletionParams,
        CompletionResponse, DidChangeTextDocumentParams, DidOpenTextDocumentParams,
        DocumentHighlight, DocumentSymbol, FoldingRange, HoverParams, InitializeParams,
        InitializeResult, InitializedParams, InlayHint, InlayHintKind, InlayHintParams, Label,
        Location, Position, PrepareRenameResult, Range, SemanticTokens, SignatureHelp, TextEdit,
        Uri, WorkspaceEdit, WorkspaceSymbol,
    },
    jsonrpc::Result as LspResult,
};

use crate::{
    backend::HoverServer,
    completion_scheduler::CompletionScheduler,
    engine_client::EngineClient,
    engine_registry::OpenDocumentRoute,
    ingress::{self, EditorIngress, EditorStateHandle, LifecycleEvent},
    inlay_refresher::InlayRefresher,
    methods::{
        self, CompletionMethodContext, DocumentMethodContext,
        text_document::{completion::completion, inlay_hint::inlay_hint},
    },
    recent_editor_saves::RecentEditorSaves,
    tests::synthetic_test_path,
};

const TEST_TIMEOUT: Duration = Duration::from_secs(2);

#[tokio::test(flavor = "current_thread")]
async fn hover_actions_survive_the_standard_hover_route() {
    let mut lsp =
        EditorLspFixture::open("struct Item; fn demo(value: Item) { let _ = val|ue; }").await;
    let id = lsp.next_id();
    lsp.send(serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "textDocument/hover",
        "params": {"textDocument": {"uri": lsp.uri}, "position": lsp.cursor}
    }))
    .await;
    let response = lsp.receive().await;
    assert_eq!(response["id"], id);
    assert_eq!(response["result"]["contents"]["value"], "value: Item");
    let command = &response["result"]["actions"][0]["commands"][0];
    assert_eq!(command["command"], "rust-analyzer.gotoLocation");
    assert_eq!(command["tooltip"], "app::Item");
    assert_eq!(command["arguments"][0]["uri"], lsp.uri.as_str());
    assert_eq!(command["arguments"][0]["range"]["start"]["character"], 7);
    lsp.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn overtaken_inlay_result_retries_the_same_request_with_the_original_coverage() {
    let mut lsp = EditorLspFixture::open("|let first = 0u32;\nlet value = 1u32;\n").await;
    let range = Range::new(Position::new(1, 0), Position::new(2, 0));
    let request = lsp.request_inlay_hints(range).await;
    let first = lsp
        .expect_inlay_attempt("|let first = 0u32;\nlet value = 1u32;\n", range)
        .await;

    // Match the publication race from typing: analysis succeeds, but its captured text has been
    // overtaken. The insertion moves `first` into the requested line and `value` out of it.
    // The client still expects line 1, even though a different binding now occupies that line.
    lsp.type_at_cursor("// 😀\n").await;
    first.complete(vec![EditorLspFixture::inlay_hint(1)]);
    let retry = lsp
        .expect_inlay_attempt("// 😀\n|let first = 0u32;\nlet value = 1u32;\n", range)
        .await;
    let hints = vec![EditorLspFixture::inlay_hint(1)];
    retry.complete(hints.clone());
    assert_eq!(lsp.expect_inlay_hints(request).await, hints);

    // A genuinely empty answer is published too. Keeping the request alive must not introduce
    // a display cache that would retain the preceding labels after a successful empty response.
    lsp.type_at_cursor(" ").await;
    let request = lsp.request_inlay_hints(range).await;
    lsp.expect_inlay_attempt("// 😀\n |let first = 0u32;\nlet value = 1u32;\n", range)
        .await
        .complete(Vec::new());
    assert!(lsp.expect_inlay_hints(request).await.is_empty());
    lsp.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn inlay_retries_preserve_original_coverage_across_full_replacements() {
    let original = "// |\nlet value = 1u32;\n// tail\n";
    let mut lsp = EditorLspFixture::open(original).await;
    let range = Range::new(Position::new(1, 0), Position::new(3, 0));
    let request = lsp.request_inlay_hints(range).await;
    let first = lsp.expect_inlay_attempt(original, range).await;

    // Full replacements have no cursor mapping, but this request only needs the newest text.
    // Shorten past its original end, then grow again while the same request remains pending.
    lsp.replace_document("// |\nlet value = 1u32;").await;
    first.complete(vec![EditorLspFixture::inlay_hint(1)]);
    let shorter = lsp
        .expect_inlay_attempt("// |\nlet value = 1u32;", range)
        .await;
    lsp.replace_document(original).await;
    shorter.complete(vec![EditorLspFixture::inlay_hint(1)]);
    let latest = lsp.expect_inlay_attempt(original, range).await;
    let hints = vec![EditorLspFixture::inlay_hint(1)];
    latest.complete(hints.clone());
    assert_eq!(lsp.expect_inlay_hints(request).await, hints);
    lsp.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn client_cancellation_stops_an_inlay_retry() {
    let mut lsp = EditorLspFixture::open("// |\nlet value = 1u32;\n").await;
    let range = Range::new(Position::new(1, 0), Position::new(2, 0));
    let request = lsp.request_inlay_hints(range).await;
    let first = lsp
        .expect_inlay_attempt("// |\nlet value = 1u32;\n", range)
        .await;
    lsp.type_at_cursor("a").await;
    first.complete(vec![EditorLspFixture::inlay_hint(1)]);
    let mut retry = lsp
        .expect_inlay_attempt("// a|\nlet value = 1u32;\n", range)
        .await;

    lsp.cancel(request).await;
    lsp.expect_cancelled_response(request).await;
    retry.expect_cancelled().await;
    lsp.type_at_cursor("b").await;
    lsp.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn did_change_retries_completion_at_rebased_position() {
    let mut lsp = EditorLspFixture::open("impl RwLo|").await;
    let request = lsp.request_completion().await;

    let mut first_attempt = lsp.expect_attempt("impl RwLo|").await;
    lsp.type_at_cursor("ck").await;
    first_attempt.expect_cancelled().await;

    let second_attempt = lsp.expect_attempt("impl RwLock|").await;
    second_attempt.complete(());

    let response = lsp.expect_completion(request).await;
    let CompletionResponse::CompletionList(response) = response else {
        panic!("completion response should be a list");
    };
    assert!(!response.is_incomplete);
    let [item] = response.items.as_slice() else {
        panic!("completion response should contain one item");
    };
    assert_eq!(item.label, "RwLock");
    assert_eq!(item.kind, Some(CompletionItemKind::Struct));

    let Some(CompletionItemTextEdit::TextEdit(primary_edit)) = &item.text_edit else {
        panic!("completion item should replace the identifier at the moved cursor");
    };
    assert_eq!(
        primary_edit.range,
        Range::new(Position::new(0, 5), Position::new(0, 11))
    );
    let import: CompletionImportData = serde_json::from_value(
        item.data
            .clone()
            .expect("completion should carry a pending import"),
    )
    .expect("pending import data");
    assert_eq!(import.position, primary_edit.range.end);
    assert_eq!(import.import.path, "std::sync::RwLock");
    assert!(item.additional_text_edits.is_none());

    lsp.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_completion_does_not_restart_after_did_change() {
    let mut lsp = EditorLspFixture::open("impl RwLock|").await;
    let request = lsp.request_completion().await;
    let mut attempt = lsp.expect_attempt("impl RwLock|").await;

    lsp.cancel(request).await;
    lsp.expect_cancelled_response(request).await;
    attempt.expect_cancelled().await;

    lsp.type_at_cursor("X").await;
    // Shutdown drains the transport and checks that no additional engine attempt was submitted.
    lsp.shutdown().await;
}

#[tokio::test(flavor = "current_thread")]
async fn sibling_change_restarts_completion_with_the_new_capture() {
    let mut lsp = EditorLspFixture::open("impl RwLock|").await;
    let sibling = lsp.open_sibling("pub struct Before;").await;
    let request = lsp.request_completion().await;
    let mut attempt = lsp.expect_attempt("impl RwLock|").await;
    lsp.change_sibling(&sibling, "pub struct After;").await;
    attempt.expect_cancelled().await;
    let next = lsp.expect_attempt("impl RwLock|").await;
    next.complete(());

    let response = lsp.expect_completion(request).await;
    let CompletionResponse::CompletionList(response) = response else {
        panic!("completion response should be a list");
    };
    assert_eq!(response.items[0].label, "RwLock");

    lsp.shutdown().await;
}

/// A real LSP transport around the editor query handlers and a controllable engine RPC.
///
/// Test scenarios use source text with `|` at the cursor. The fixture handles JSON-RPC framing,
/// document versions, timeouts, and server shutdown so each test can show only the order of editor
/// messages and semantic attempts that matters to it.
struct EditorLspFixture {
    client_input: DuplexStream,
    client_output: BufReader<DuplexStream>,
    server: JoinHandle<()>,
    engine_server: JoinHandle<()>,
    attempts: mpsc::UnboundedReceiver<ObservedCompletionAttempt>,
    inlay_attempts: mpsc::UnboundedReceiver<ObservedInlayAttempt>,
    opened: Arc<Notify>,
    changed: Arc<Notify>,
    workspace: PathBuf,
    uri: Uri,
    cursor: Position,
    version: i32,
    next_request_id: i64,
}

impl EditorLspFixture {
    async fn open(marked_text: &str) -> Self {
        let (text, cursor) = Self::text_and_cursor(marked_text);
        let (engine_client, attempts, inlay_attempts, engine_server) = GatedEditorEngine::spawn();
        let editor = EditorStateHandle::default();
        let scheduler = CompletionScheduler::default();
        let opened = Arc::new(Notify::new());
        let changed = Arc::new(Notify::new());
        let (service, socket) = crate::stdio::build_service({
            let engine_client = engine_client.clone();
            let opened = Arc::clone(&opened);
            let changed = Arc::clone(&changed);
            move |_| RawEditorBackend {
                engine_client,
                opened,
                changed,
                hover_navigation: std::sync::OnceLock::new(),
            }
        });
        let service = EditorIngress::new(
            service,
            editor,
            InlayRefresher::default(),
            RecentEditorSaves::default(),
            scheduler,
        );
        let (client_input, server_input) = tokio::io::duplex(64 * 1024);
        let (server_output, client_output) = tokio::io::duplex(64 * 1024);
        let server = tokio::spawn(Server::new(server_input, server_output, socket).serve(service));
        let workspace = synthetic_test_path("workspace");
        let path = workspace.join("src/lib.rs");
        let workspace_uri =
            path_to_file_uri(&workspace).expect("test workspace should convert to URI");
        let uri = path_to_file_uri(&path).expect("test document should convert to URI");
        let mut fixture = Self {
            client_input,
            client_output: BufReader::new(client_output),
            server,
            engine_server,
            attempts,
            inlay_attempts,
            opened,
            changed,
            workspace,
            uri,
            cursor,
            version: 1,
            next_request_id: 2,
        };

        fixture
            .send(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {
                    "capabilities": {
                        "experimental": {
                            "hoverActions": true,
                            "commands": {"commands": ["rust-analyzer.gotoLocation"]}
                        }
                    },
                    "rootUri": workspace_uri.as_str(),
                    "workspaceFolders": [{ "uri": workspace_uri.as_str(), "name": "workspace" }]
                }
            }))
            .await;
        let initialized = fixture.receive().await;
        assert_eq!(initialized["id"], 1);
        assert!(initialized.get("error").is_none());

        fixture
            .send(serde_json::json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            }))
            .await;
        fixture
            .send(serde_json::json!({
                "jsonrpc": "2.0",
                "method": "textDocument/didOpen",
                "params": {
                    "textDocument": {
                        "uri": fixture.uri.as_str(),
                        "languageId": "rust",
                        "version": fixture.version,
                        "text": text
                    }
                }
            }))
            .await;
        tokio::time::timeout(TEST_TIMEOUT, fixture.opened.notified())
            .await
            .expect("didOpen should publish the test route");

        fixture
    }

    async fn request_completion(&mut self) -> i64 {
        let id = self.next_id();
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "textDocument/completion",
            "params": {
                "textDocument": { "uri": self.uri.as_str() },
                "position": self.cursor
            }
        }))
        .await;
        id
    }

    async fn request_inlay_hints(&mut self, range: Range) -> i64 {
        let id = self.next_id();
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "textDocument/inlayHint",
            "params": {
                "textDocument": { "uri": self.uri.as_str() },
                "range": range
            }
        }))
        .await;
        id
    }

    async fn expect_inlay_attempt(
        &mut self,
        marked_text: &str,
        range: Range,
    ) -> PendingAttempt<Vec<InlayHint>> {
        let (text, _) = Self::text_and_cursor(marked_text);
        let observed = tokio::time::timeout(TEST_TIMEOUT, self.inlay_attempts.recv())
            .await
            .expect("inlay attempt should start")
            .expect("test engine should report its inlay attempt");
        assert_eq!(observed.input.document().text(), text);
        assert_eq!(observed.input.range(), range);
        PendingAttempt {
            release: observed.release,
        }
    }

    async fn expect_inlay_hints(&mut self, id: i64) -> Vec<InlayHint> {
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        assert!(response.get("error").is_none(), "{response}");
        serde_json::from_value(response["result"].clone())
            .expect("LSP response should contain inlay hints")
    }

    fn inlay_hint(line: u32) -> InlayHint {
        InlayHint {
            position: Position::new(line, 9),
            label: Label::String(": u32".to_string()),
            kind: Some(InlayHintKind::Type),
            text_edits: None,
            tooltip: None,
            padding_left: None,
            padding_right: None,
            data: None,
        }
    }

    async fn open_sibling(&mut self, text: &str) -> Uri {
        let path = self.workspace.join("src/sibling.rs");
        let uri = path_to_file_uri(path).expect("sibling path should convert to URI");
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didOpen",
            "params": {
                "textDocument": {
                    "uri": uri.as_str(),
                    "languageId": "rust",
                    "version": 1,
                    "text": text
                }
            }
        }))
        .await;
        tokio::time::timeout(TEST_TIMEOUT, self.opened.notified())
            .await
            .expect("sibling didOpen should publish its route");
        uri
    }

    async fn change_sibling(&mut self, uri: &Uri, text: &str) {
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": uri.as_str(), "version": 2 },
                "contentChanges": [{ "text": text }]
            }
        }))
        .await;
        tokio::time::timeout(TEST_TIMEOUT, self.changed.notified())
            .await
            .expect("sibling didChange should reach its handler");
    }

    async fn type_at_cursor(&mut self, text: &str) {
        self.version += 1;
        let position = self.cursor;
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": self.uri.as_str(), "version": self.version },
                "contentChanges": [{
                    "range": { "start": position, "end": position },
                    "text": text
                }]
            }
        }))
        .await;
        tokio::time::timeout(TEST_TIMEOUT, self.changed.notified())
            .await
            .expect("didChange should reach its handler");
        Self::advance_position(&mut self.cursor, text);
    }

    async fn replace_document(&mut self, marked_text: &str) {
        let (text, cursor) = Self::text_and_cursor(marked_text);
        self.version += 1;
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "textDocument/didChange",
            "params": {
                "textDocument": { "uri": self.uri.as_str(), "version": self.version },
                "contentChanges": [{ "text": text }]
            }
        }))
        .await;
        tokio::time::timeout(TEST_TIMEOUT, self.changed.notified())
            .await
            .expect("full replacement should reach its handler");
        self.cursor = cursor;
    }

    async fn expect_attempt(&mut self, marked_text: &str) -> PendingAttempt<()> {
        let (expected_text, expected_position) = Self::text_and_cursor(marked_text);
        let observed = tokio::time::timeout(TEST_TIMEOUT, self.attempts.recv())
            .await
            .expect("semantic completion attempt should start")
            .expect("test engine should report its completion attempt");
        assert_eq!(observed.input.position(), expected_position);
        assert_eq!(observed.input.document().text(), expected_text);
        PendingAttempt {
            release: observed.release,
        }
    }

    async fn expect_completion(&mut self, id: i64) -> CompletionResponse {
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        assert!(response.get("error").is_none());
        serde_json::from_value(response["result"].clone())
            .expect("LSP response should contain a completion value")
    }

    async fn cancel(&mut self, id: i64) {
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "$/cancelRequest",
            "params": { "id": id }
        }))
        .await;
    }

    async fn expect_cancelled_response(&mut self, id: i64) {
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        assert!(
            response.get("error").is_some(),
            "cancelled request must not publish a query value"
        );
    }

    async fn shutdown(mut self) {
        let id = self.next_id();
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "shutdown",
            "params": null
        }))
        .await;
        let response = self.receive().await;
        assert_eq!(response["id"], id);
        assert!(response.get("error").is_none());
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": "exit"
        }))
        .await;
        drop(self.client_input);

        tokio::time::timeout(TEST_TIMEOUT, self.server)
            .await
            .expect("raw LSP server should stop after exit")
            .expect("raw LSP server task should not panic");

        // The LSP service has dropped its engine client. Wait for the RPC server and all its
        // handlers to finish before checking the remaining observations. An empty queue while
        // those tasks are still running would not establish that no extra attempt was submitted.
        tokio::time::timeout(TEST_TIMEOUT, self.engine_server)
            .await
            .expect("engine RPC server should stop after its client is dropped")
            .expect("engine RPC handlers should not panic");
        assert!(
            self.attempts.recv().await.is_none(),
            "no unobserved completion attempt should remain after shutdown"
        );
        assert!(
            self.inlay_attempts.recv().await.is_none(),
            "no unobserved inlay attempt should remain after shutdown"
        );
    }

    async fn send(&mut self, value: serde_json::Value) {
        let body = serde_json::to_vec(&value).expect("LSP test message should serialize");
        let header = format!("Content-Length: {}\r\n\r\n", body.len());
        self.client_input
            .write_all(header.as_bytes())
            .await
            .expect("LSP test header should write");
        self.client_input
            .write_all(&body)
            .await
            .expect("LSP test body should write");
        self.client_input
            .flush()
            .await
            .expect("LSP test message should flush");
    }

    async fn receive(&mut self) -> serde_json::Value {
        let mut content_length = None;
        loop {
            let mut line = String::new();
            tokio::time::timeout(TEST_TIMEOUT, self.client_output.read_line(&mut line))
                .await
                .expect("LSP response should arrive")
                .expect("LSP test header should read");
            assert!(
                !line.is_empty(),
                "LSP output ended before a complete header"
            );
            if line == "\r\n" {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length:") {
                content_length = Some(
                    value
                        .trim()
                        .parse::<usize>()
                        .expect("content length should be numeric"),
                );
            }
        }

        let mut body = vec![0; content_length.expect("LSP output should include content length")];
        tokio::time::timeout(TEST_TIMEOUT, self.client_output.read_exact(&mut body))
            .await
            .expect("complete LSP response body should arrive")
            .expect("LSP test body should read");
        serde_json::from_slice(&body).expect("LSP output should contain JSON")
    }

    fn next_id(&mut self) -> i64 {
        let id = self.next_request_id;
        self.next_request_id += 1;
        id
    }

    fn text_and_cursor(marked_text: &str) -> (String, Position) {
        let marker = marked_text
            .find('|')
            .expect("editor fixture text should contain a cursor marker");
        assert!(
            !marked_text[marker + 1..].contains('|'),
            "editor fixture text should contain exactly one cursor marker"
        );
        let before = &marked_text[..marker];
        let line = u32::try_from(before.matches('\n').count())
            .expect("fixture line number should fit into u32");
        let character = u32::try_from(
            before
                .rsplit_once('\n')
                .map_or(before, |(_, line)| line)
                .encode_utf16()
                .count(),
        )
        .expect("fixture character offset should fit into u32");
        let mut text = marked_text.to_string();
        text.remove(marker);
        (text, Position::new(line, character))
    }

    fn advance_position(position: &mut Position, text: &str) {
        for character in text.chars() {
            if character == '\n' {
                position.line += 1;
                position.character = 0;
            } else {
                position.character += u32::try_from(character.len_utf16())
                    .expect("one UTF-16 character width should fit into u32");
            }
        }
    }
}

struct PendingAttempt<T> {
    release: oneshot::Sender<T>,
}

impl<T> PendingAttempt<T> {
    fn complete(self, value: T) {
        assert!(
            self.release.send(value).is_ok(),
            "semantic attempt should still be running"
        );
    }

    async fn expect_cancelled(&mut self) {
        tokio::time::timeout(TEST_TIMEOUT, self.release.closed())
            .await
            .expect("semantic attempt should be cancelled");
    }
}

#[derive(Clone)]
struct RawEditorBackend {
    engine_client: EngineClient,
    opened: Arc<Notify>,
    changed: Arc<Notify>,
    hover_navigation: std::sync::OnceLock<HoverNavigation>,
}

impl HoverServer for RawEditorBackend {
    async fn hover_with_actions(&self, params: HoverParams) -> LspResult<Option<HoverResult>> {
        let captured = ingress::document_request()
            .expect("hover should run inside ordered ingress")
            .map_err(|unavailable| methods::temporarily_unavailable(unavailable.reason()))?;
        let context = DocumentMethodContext::new(self.engine_client.clone(), captured);
        let navigation = *self.hover_navigation.get().expect("initialized client");
        methods::text_document::hover::hover(context, params, navigation).await
    }
}

impl LanguageServer for RawEditorBackend {
    async fn initialize(&self, params: InitializeParams) -> LspResult<InitializeResult> {
        let capabilities =
            rg_lsp_proto::ClientCapabilities::from_lsp_client_capabilities(&params.capabilities);
        self.hover_navigation
            .set(capabilities.hover_navigation)
            .expect("initialize once");
        Ok(methods::initialize())
    }

    async fn initialized(&self, _: InitializedParams) {}

    async fn shutdown(&self) -> LspResult<()> {
        Ok(())
    }

    async fn did_open(&self, _: DidOpenTextDocumentParams) {
        let Some(LifecycleEvent::Open { document, route }) = ingress::lifecycle_event().await
        else {
            panic!("raw didOpen should carry its ingress lifecycle event");
        };
        route.publish(Ok(Some(OpenDocumentRoute::new(
            self.engine_client.clone(),
            NormalizedPathBuf::from_absolute(document.path())
                .expect("opened test document path should normalize"),
        ))));
        self.opened.notify_one();
    }

    async fn did_change(&self, _: DidChangeTextDocumentParams) {
        self.changed.notify_one();
    }

    async fn completion(&self, params: CompletionParams) -> LspResult<Option<CompletionResponse>> {
        let captured = ingress::document_request()
            .expect("raw completion should run inside ordered ingress")
            .map_err(|unavailable| methods::temporarily_unavailable(unavailable.reason()))?;
        let request = ingress::completion_request().ok_or_else(|| {
            methods::internal_error(anyhow::anyhow!(
                "raw completion has no logical request token"
            ))
        })?;
        let document = DocumentMethodContext::new(self.engine_client.clone(), captured);
        let context = CompletionMethodContext::new(
            document,
            request,
            CompletionClientCapabilities::default(),
        );
        completion(context, params).await
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> LspResult<Option<Vec<InlayHint>>> {
        let captured = ingress::document_request()
            .expect("raw inlay request should run inside ordered ingress")
            .map_err(|unavailable| methods::temporarily_unavailable(unavailable.reason()))?;
        let context = DocumentMethodContext::new(self.engine_client.clone(), captured);
        inlay_hint(context, params).await
    }
}

#[derive(Clone)]
struct GatedEditorEngine {
    attempts: mpsc::UnboundedSender<ObservedCompletionAttempt>,
    inlay_attempts: mpsc::UnboundedSender<ObservedInlayAttempt>,
}

impl GatedEditorEngine {
    fn spawn() -> (
        EngineClient,
        mpsc::UnboundedReceiver<ObservedCompletionAttempt>,
        mpsc::UnboundedReceiver<ObservedInlayAttempt>,
        JoinHandle<()>,
    ) {
        let (attempts, attempt_rx) = mpsc::unbounded_channel();
        let (inlay_attempts, inlay_rx) = mpsc::unbounded_channel();
        let engine = Self {
            attempts,
            inlay_attempts,
        };
        let (client_transport, server_transport) = tarpc::transport::channel::unbounded();
        let server = BaseChannel::with_defaults(server_transport);
        let engine_server = tokio::spawn(
            server
                .execute(engine.serve())
                .for_each_concurrent(None, |response| response),
        );
        let client =
            EngineServiceClient::new(TarpcClientConfig::default(), client_transport).spawn();
        (
            EngineClient::new(client),
            attempt_rx,
            inlay_rx,
            engine_server,
        )
    }
}

impl EngineService for GatedEditorEngine {
    async fn completion(
        self,
        _: context::Context,
        input: DocumentPositionSnapshot,
        _: CompletionClientCapabilities,
    ) -> Result<QueryValue<CompletionResult>, QueryError> {
        let (release, released) = oneshot::channel();
        self.attempts
            .send(ObservedCompletionAttempt {
                input: input.clone(),
                release,
            })
            .expect("test should observe every completion RPC");
        let _ = released.await;

        let scope = QueryScope::Editor {
            target: Some(input.document().target().clone()),
            open_documents_revision: input.snapshot().editor().revision(),
        };
        Ok(QueryValue::new(
            CompletionResult {
                items: vec![CompletionCandidate {
                    item: CompletionItem {
                        label: "RwLock".to_string(),
                        kind: Some(CompletionItemKind::Struct),
                        text_edit: Some(CompletionItemTextEdit::TextEdit(TextEdit::new(
                            Range::new(Position::new(0, 5), input.position()),
                            "RwLock".to_string(),
                        ))),
                        ..CompletionItem::default()
                    },
                    import: Some(CompletionImport {
                        path: "std::sync::RwLock".to_string(),
                        anonymous: false,
                    }),
                }],
                ..Default::default()
            },
            scope,
        ))
    }

    async fn resolve_completion_import(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
        _: CompletionImport,
        _: Option<CompletionImportCandidate>,
    ) -> Result<QueryValue<Option<TextEdit>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    // This deliberately narrow test engine implements the remaining RPC surface only so the
    // generated tarpc client is real. Calling any unsupported method is a test bug.
    async fn initialize(
        self,
        _: context::Context,
        _: PathBuf,
        _: EngineConfig,
    ) -> EngineResult<ProjectInitialization> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn invalidate_editor_snapshot(
        self,
        _: context::Context,
        _: OpenDocumentsRevision,
    ) -> EngineResult<()> {
        Ok(())
    }

    async fn initialized(self, _: context::Context) -> EngineResult<()> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn did_save(self, _: context::Context, _: SaveProposal) -> EngineResult<u64> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn external_project_changes(
        self,
        _: context::Context,
        _: SavedProjectChanges,
    ) -> EngineResult<()> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn goto_definition(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
    ) -> Result<QueryValue<Vec<Location>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn goto_type_definition(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
    ) -> Result<QueryValue<Vec<Location>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn goto_implementation(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
    ) -> Result<QueryValue<Vec<Location>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn references(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
        _: bool,
    ) -> Result<QueryValue<Vec<Location>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn prepare_rename(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
    ) -> Result<QueryValue<Option<PrepareRenameResult>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn rename(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
        _: String,
        _: bool,
    ) -> Result<QueryValue<Option<WorkspaceEdit>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn document_highlight(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
    ) -> Result<QueryValue<Vec<DocumentHighlight>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn hover(
        self,
        _: context::Context,
        input: DocumentPositionSnapshot,
        navigation: HoverNavigation,
    ) -> Result<QueryValue<Option<HoverResult>>, QueryError> {
        assert_eq!(navigation, HoverNavigation::Location);
        let location = Location::new(
            path_to_file_uri(input.document().path()).expect("file URI"),
            Range::new(Position::new(0, 7), Position::new(0, 11)),
        );
        let hover = serde_json::from_value(serde_json::json!({
            "contents": {"kind": "markdown", "value": "value: Item"},
            "actions": [{
                "title": "Go to ",
                "commands": [{
                    "title": "Item",
                    "tooltip": "app::Item",
                    "command": "rust-analyzer.gotoLocation",
                    "arguments": [location]
                }]
            }]
        }))
        .expect("extended hover");
        let scope = QueryScope::Editor {
            target: Some(input.document().target().clone()),
            open_documents_revision: input.snapshot().editor().revision(),
        };
        Ok(QueryValue::new(Some(hover), scope))
    }

    async fn signature_help(
        self,
        _: context::Context,
        _: DocumentPositionSnapshot,
        _: SignatureHelpClientCapabilities,
    ) -> Result<QueryValue<Option<SignatureHelp>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn code_action(
        self,
        _: context::Context,
        _: DocumentRangeSnapshot,
        _: CodeActionRequestContext,
    ) -> Result<QueryValue<Vec<CodeAction>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn formatting(
        self,
        _: context::Context,
        _: EditorDocumentSnapshot,
    ) -> Result<QueryValue<Option<Vec<TextEdit>>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn document_symbol(
        self,
        _: context::Context,
        _: DocumentSnapshot,
    ) -> Result<QueryValue<Vec<DocumentSymbol>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn folding_range(
        self,
        _: context::Context,
        _: EditorDocumentSnapshot,
        _: FoldingClientCapabilities,
    ) -> Result<QueryValue<Vec<FoldingRange>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn semantic_tokens(
        self,
        _: context::Context,
        _: DocumentSnapshot,
        _: Option<Range>,
    ) -> Result<QueryValue<SemanticTokens>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn inlay_hint(
        self,
        _: context::Context,
        input: DocumentRangeSnapshot,
    ) -> Result<QueryValue<Vec<InlayHint>>, QueryError> {
        let (release, released) = oneshot::channel();
        let scope = QueryScope::Editor {
            target: Some(input.document().target().clone()),
            open_documents_revision: input.snapshot().editor().revision(),
        };
        self.inlay_attempts
            .send(ObservedInlayAttempt { input, release })
            .expect("test should observe every inlay RPC");
        let hints = released
            .await
            .expect("test should finish the inlay attempt");
        Ok(QueryValue::new(hints, scope))
    }

    async fn workspace_symbol(
        self,
        _: context::Context,
        _: EditorSnapshot,
        _: String,
    ) -> Result<QueryValue<Vec<WorkspaceSymbol>>, QueryError> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn reindex_workspace(self, _: context::Context) -> EngineResult<()> {
        panic!("test engine only supports editor query scenarios")
    }

    async fn shutdown(self, _: context::Context) -> EngineResult<()> {
        panic!("test engine only supports editor query scenarios")
    }
}

struct ObservedCompletionAttempt {
    input: DocumentPositionSnapshot,
    release: oneshot::Sender<()>,
}

struct ObservedInlayAttempt {
    input: DocumentRangeSnapshot,
    release: oneshot::Sender<Vec<InlayHint>>,
}
