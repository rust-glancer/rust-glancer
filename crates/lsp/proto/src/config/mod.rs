mod analysis;
mod cargo;
mod cfg;
mod diagnostics;
mod inlay_hints;
mod proc_macros;
mod sysroot;

use gen_lsp_types::LspAny;
use serde::{Deserialize, Serialize};

pub use self::{
    analysis::AnalysisConfig,
    cargo::{CargoMetadataConfig, CargoMetadataTarget},
    cfg::AnalysisCfgConfig,
    diagnostics::DiagnosticsConfig,
    inlay_hints::InlayHintsConfig,
    proc_macros::{ProcMacroConfig, ProcMacroDisable},
    sysroot::SysrootDiscovery,
};

/// Configuration needed to start one analysis engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct EngineConfig {
    pub analysis: AnalysisConfig,
    pub diagnostics: DiagnosticsConfig,
    pub inlay_hints: InlayHintsConfig,
}

impl EngineConfig {
    pub fn from_initialization_options(options: Option<&LspAny>) -> anyhow::Result<Self> {
        Ok(Self {
            analysis: AnalysisConfig::from_initialization_options(options)?,
            diagnostics: DiagnosticsConfig::from_initialization_options(options)?,
            inlay_hints: InlayHintsConfig::from_initialization_options(options)?,
        })
    }
}

fn section<'a>(
    options: Option<&'a LspAny>,
    key: &'static str,
) -> Option<&'a gen_lsp_types::LspObject> {
    options
        .and_then(LspAny::as_object)
        .and_then(|options| options.get(key))
        .and_then(LspAny::as_object)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::EngineConfig;

    #[test]
    fn parses_engine_configuration() {
        let options = json!({
            "cache": {
                "reuseOnStartup": false,
            },
            "cfg": {
                "test": false,
            },
            "diagnostics": {
                "onSave": true,
            },
            "inlayHints": {
                "maxLength": 0,
            },
        });

        let config = EngineConfig::from_initialization_options(Some(&options))
            .expect("engine config should parse");

        assert!(!config.analysis.cfg.test);
        assert!(!config.analysis.reuse_cache);
        assert!(config.diagnostics.on_save);
        assert_eq!(config.inlay_hints.max_length, 0);
        assert_eq!(EngineConfig::default().inlay_hints.max_length, 25);
    }
}
