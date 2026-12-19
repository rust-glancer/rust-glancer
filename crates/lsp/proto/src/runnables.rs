//! The Cargo subset of rust-analyzer's `experimental/runnables` request.
//! Keep Cargo and harness arguments separate so editors can build without running.

use std::path::PathBuf;

use gen_lsp_types::{LocationLink, Position, TextDocumentIdentifier};
use serde::{Deserialize, Serialize};

pub const RUNNABLES_METHOD: &str = "experimental/runnables";

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnablesParams {
    pub text_document: TextDocumentIdentifier,
    pub position: Option<Position>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename = "cargo")]
pub struct CargoRunnable {
    pub label: String,
    pub action: RunnableAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub location: Option<LocationLink>,
    pub args: CargoRunnableArgs,
}

/// The action to present in an editor, independent of the Cargo target kind (lib, bin, etc.).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum RunnableAction {
    Binary,
    Test,
    TestModule,
    AllTests,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CargoRunnableArgs {
    pub workspace_root: PathBuf,
    pub cwd: PathBuf,
    pub cargo_args: Vec<String>,
    pub executable_args: Vec<String>,
    /// Match the executable in Cargo's JSON stream even if an integration test
    /// also builds a binary of the same name.
    pub package_id: String,
    pub target_name: String,
    pub target_kind: String,
}
