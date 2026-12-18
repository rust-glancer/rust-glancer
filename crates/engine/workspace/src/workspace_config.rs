//! Shared workspace settings and their merge with editor overrides.

use std::{
    error::Error,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use rg_proc_macro_expander::registry::{DisabledExpander, ProcExpanderRegistryOptions};
use rg_std::{MemorySize, io::read_to_string_limited};
use serde::Deserialize;

use crate::{WorkspaceMetadataError, WorkspaceMetadataResult};

const CONFIG_PATH: &str = ".rust-glancer/config.toml";
const MAX_CONFIG_BYTES: u64 = 128 * 1024;

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub(crate) struct WorkspaceConfig {
    proc_macros: ProcMacroConfig,
}

impl WorkspaceConfig {
    /// Read the shared file on each workspace load so reindex uses the latest settings.
    pub(crate) fn proc_expander_options(
        root: &Path,
        editor: &ProcMacroConfig,
    ) -> WorkspaceMetadataResult<ProcExpanderRegistryOptions> {
        let path = root.join(CONFIG_PATH);
        let config_error = |error| WorkspaceMetadataError::Config {
            path: path.clone(),
            error,
        };
        let shared = Self::read(&path).map_err(config_error)?.proc_macros;

        let paths = |editor: Option<&[PathBuf]>, shared: Option<&[PathBuf]>| {
            editor
                .or(shared)
                .unwrap_or_default()
                .iter()
                .map(|path| root.join(path))
                .collect()
        };
        let disable = editor
            .disable
            .as_deref()
            .or(shared.disable.as_deref())
            .unwrap_or_default();
        let disable = disable
            .iter()
            .map(|rule| {
                DisabledExpander::new(
                    &rule.package,
                    &rule.source,
                    &rule.version,
                    &rule.kind,
                    &rule.export,
                )
                .map_err(|error| {
                    if editor.disable.is_some() {
                        WorkspaceMetadataError::ExpanderRegistry(
                            error.context("editor procMacros.disable").into(),
                        )
                    } else {
                        config_error(error.into())
                    }
                })
            })
            .collect::<WorkspaceMetadataResult<_>>()?;

        Ok(ProcExpanderRegistryOptions {
            bundles: paths(editor.bundles.as_deref(), shared.bundles.as_deref()),
            registries: paths(editor.registries.as_deref(), shared.registries.as_deref()),
            disable,
        })
    }

    fn read(path: &Path) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Err("expected a regular workspace config file".into());
        }
        let text = read_to_string_limited(File::open(path)?, MAX_CONFIG_BYTES)?;
        Ok(toml_edit::de::from_str(&text)?)
    }
}

/// An omitted option inherits the value from the shared file. An empty list replaces it.
#[derive(Debug, Clone, Default, PartialEq, Eq, MemorySize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcMacroConfig {
    pub bundles: Option<Vec<PathBuf>>,
    pub registries: Option<Vec<PathBuf>>,
    pub disable: Option<Vec<ProcMacroDisable>>,
}

#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProcMacroDisable {
    pub package: String,
    pub source: String,
    pub version: String,
    pub kind: String,
    pub export: String,
}
