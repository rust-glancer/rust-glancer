//! Engine-to-server side effects that are not semantic request responses.
//!
//! Engines do not know about a concrete LSP client. They publish protocol-level progress,
//! diagnostics, file dependencies and refresh requests here. The server handles file watching
//! locally and applies editor currency and presentation policy to client-facing requests.

use std::path::PathBuf;

use gen_lsp_types::{Diagnostic, ProgressToken};
use serde::{Deserialize, Serialize};

use crate::ObservedFile;

/// A side effect for the server to handle on behalf of one engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ServiceNotification {
    /// Additional files first observed by this engine since its previous batch.
    WatchFiles(Vec<ObservedFile>),
    PublishDiagnostics {
        path: PathBuf,
        diagnostics: Vec<Diagnostic>,
        /// Exact saved source observed when this Cargo result was prepared for publication.
        ///
        /// The server compares these bytes with the current open document text. `None` covers
        /// deleted or unreadable files and can only be published to a document that is not open.
        saved_text: Option<String>,
    },
    BeginWorkDoneProgress {
        token: ProgressToken,
        title: String,
        message: Option<String>,
    },
    EndWorkDoneProgress {
        token: ProgressToken,
        message: Option<String>,
    },
    InlayHintRefresh,
    LogMessage {
        level: ServiceLogLevel,
        message: String,
    },
}

/// Client-facing log severity requested by the service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceLogLevel {
    Error,
    Warning,
    Info,
    Log,
}
