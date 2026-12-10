use std::path::PathBuf;

use anyhow::Context as _;
use gen_lsp_types::{LspAny, LspObject};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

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
        let settings = settings
            .as_object()
            .context("rust-glancer procMacros must be an object")?;
        for key in settings.keys() {
            anyhow::ensure!(
                matches!(key.as_str(), "bundles" | "registries" | "disable"),
                "unknown rust-glancer procMacros option {key}"
            );
        }
        Ok(Self {
            bundles: Self::list(settings, "bundles")?,
            registries: Self::list(settings, "registries")?,
            disable: Self::list(settings, "disable")?,
        })
    }

    fn list<T: DeserializeOwned>(
        settings: &LspObject,
        key: &str,
    ) -> anyhow::Result<Option<Vec<T>>> {
        settings
            .get(key)
            .map(Vec::deserialize)
            .transpose()
            .with_context(|| format!("parse rust-glancer procMacros.{key}"))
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
    fn invalid_proc_macro_setting_reports_the_field_and_cause() {
        let options = json!({"procMacros": {"bundles": "local"}});
        let error = EngineConfig::from_initialization_options(Some(&options)).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("procMacros.bundles"), "{message}");
        assert!(message.contains("expected a sequence"), "{message}");
    }
}
