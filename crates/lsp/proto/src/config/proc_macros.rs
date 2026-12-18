use std::path::PathBuf;

use anyhow::Context as _;
use gen_lsp_types::LspAny;
use serde::{Deserialize, Serialize};

/// Editor overrides sent in `initializationOptions.procMacros`.
/// `None` inherits the workspace value and an empty list clears it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcMacroConfig {
    pub bundles: Option<Vec<PathBuf>>,
    pub registries: Option<Vec<PathBuf>>,
    pub disable: Option<Vec<ProcMacroDisable>>,
}

impl ProcMacroConfig {
    pub(super) fn from_initialization_options(options: Option<&LspAny>) -> anyhow::Result<Self> {
        let Some(settings) = options.and_then(|options| options.get("procMacros")) else {
            return Ok(Self::default());
        };
        // Serde also accepts positional arrays for structs and treats null as an
        // omitted Option. Only an omitted setting should inherit the shared list.
        let fields = settings
            .as_object()
            .context("rust-glancer procMacros must be an object")?;
        for (key, value) in fields {
            anyhow::ensure!(
                !value.is_null(),
                "rust-glancer procMacros.{key} cannot be null"
            );
        }
        Self::deserialize(settings).context("parse rust-glancer procMacros")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcMacroDisable {
    pub package: String,
    pub source: String,
    pub version: String,
    pub kind: String,
    pub export: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use crate::EngineConfig;

    #[test]
    fn rejects_invalid_proc_macro_overrides() {
        for settings in [
            json!({"bundles": "local"}),
            json!({"registries": null}),
            json!({"bundle": ["local"]}),
        ] {
            let options = json!({"procMacros": settings});
            let error = EngineConfig::from_initialization_options(Some(&options)).unwrap_err();
            assert!(
                error.to_string().contains("procMacros"),
                "{options}: {error:#}"
            );
        }
    }
}
