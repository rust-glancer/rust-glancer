//! Shared protocol contracts between the Rust Glancer LSP server and analysis engines.
//!
//! This crate owns the request, configuration, and notification types that must be understood on
//! both sides of the LSP/engine boundary. Keeping those contracts here lets the server orchestrate
//! work without depending on engine internals, and lets engine implementations publish results in a
//! common shape.

mod client_capabilities;
mod code_action;
mod completion;
mod config;
mod error;
mod file_uri;
mod folding;
mod notifications;
mod query;
mod runnables;
mod saved_source;
mod semantic_tokens;
mod service;
mod signature_help;
mod snapshot;
mod watched_files;

pub use self::{
    client_capabilities::ClientCapabilities,
    code_action::{
        CodeActionClientCapabilities, CodeActionRequestContext, CodeActionRequestKinds,
        CodeActionRequestTrigger,
    },
    completion::{
        CompletionCandidate, CompletionClientCapabilities, CompletionImport,
        CompletionImportCandidate, CompletionImportData, CompletionImportSite, CompletionResult,
    },
    config::{
        AnalysisCfgConfig, AnalysisConfig, CargoMetadataConfig, CargoMetadataTarget,
        DiagnosticsConfig, EngineConfig, InlayHintsConfig, ProcMacroConfig, ProcMacroDisable,
        SysrootDiscovery,
    },
    error::EngineError,
    file_uri::{FileUriError, file_uri_to_path, path_for_editor, path_to_file_uri},
    folding::FoldingClientCapabilities,
    notifications::{ServiceLogLevel, ServiceNotification},
    query::{QueryError, QueryScope, QueryValue},
    runnables::{
        CargoRunnable, CargoRunnableArgs, RUNNABLES_METHOD, RunnableAction, RunnablesParams,
    },
    saved_source::{CapturedSourceInput, SaveProposal, SavedProjectChanges},
    semantic_tokens::{SEMANTIC_TOKEN_MODIFIERS, SEMANTIC_TOKEN_TYPES, semantic_tokens_legend},
    service::{
        EngineResult, EngineService, EngineServiceClient, NotificationsService,
        NotificationsServiceClient, ProjectInitialization, SysrootIssue,
    },
    signature_help::SignatureHelpClientCapabilities,
    snapshot::{
        DocumentPositionSnapshot, DocumentRangeSnapshot, DocumentRevision, DocumentSnapshot,
        EditorDocumentSnapshot, EditorSnapshot, OpenDocumentSession, OpenDocumentsRevision,
        TargetDocumentRevision,
    },
    watched_files::{FileIdentity, ObservedFile, is_rust_or_cargo_file},
};
