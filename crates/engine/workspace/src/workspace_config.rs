//! Shared workspace settings and their merge with editor overrides.

use std::{
    error::Error,
    fs::{self, File},
    io,
    path::{Path, PathBuf},
};

use rg_proc_macro_expander::registry::{DisabledExpander, ProcExpanderRegistryOptions};
use rg_std::{MemorySize, io::read_to_string_limited};
use toml_edit::{Document, Item, TableLike};

use crate::{WorkspaceMetadataError, WorkspaceMetadataResult};

const CONFIG_PATH: &str = ".rust-glancer/config.toml";
const MAX_CONFIG_BYTES: u64 = 128 * 1024;

type ConfigResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Default)]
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

    fn read(path: &Path) -> ConfigResult<Self> {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.into()),
        };
        if !metadata.is_file() {
            return Err("expected a regular workspace config file".into());
        }
        let text = read_to_string_limited(File::open(path)?, MAX_CONFIG_BYTES)?;
        let mut table = Document::parse(text)?.into_table();
        for (key, _) in table.iter() {
            if key != "proc-macros" {
                return Err(format!("unknown workspace config key {key}").into());
            }
        }
        let proc_macros = table
            .get_mut("proc-macros")
            .map(|item| {
                ProcMacroConfig::parse(
                    item.as_table_like_mut()
                        .ok_or("expected a [proc-macros] table")?,
                )
            })
            .transpose()?
            .unwrap_or_default();
        Ok(Self { proc_macros })
    }
}

/// An omitted option inherits the value from the shared file. An empty list replaces it.
#[derive(Debug, Clone, Default, PartialEq, Eq, MemorySize)]
pub struct ProcMacroConfig {
    pub bundles: Option<Vec<PathBuf>>,
    pub registries: Option<Vec<PathBuf>>,
    pub disable: Option<Vec<ProcMacroDisable>>,
}

impl ProcMacroConfig {
    fn parse(table: &mut dyn TableLike) -> ConfigResult<Self> {
        for (key, _) in table.iter() {
            if !matches!(key, "bundles" | "registries" | "disable") {
                return Err(format!("unknown proc-macros key {key}").into());
            }
        }
        let disable = table
            .remove("disable")
            .map(|item| -> ConfigResult<_> {
                let value = item
                    .into_value()
                    .map_err(|_| "expected an array for proc-macros.disable")?;
                let entries = value
                    .as_array()
                    .ok_or("expected an array for proc-macros.disable")?;
                entries
                    .iter()
                    .map(|entry| {
                        ProcMacroDisable::parse(
                            entry
                                .as_inline_table()
                                .ok_or("expected a table in proc-macros.disable")?,
                        )
                    })
                    .collect()
            })
            .transpose()?;
        let paths = |key| -> ConfigResult<Option<Vec<PathBuf>>> {
            let Some(item) = table.get(key) else {
                return Ok(None);
            };
            let paths = item
                .as_array()
                .ok_or_else(|| format!("expected an array for proc-macros.{key}"))?;
            paths
                .iter()
                .map(|value| {
                    value.as_str().map(PathBuf::from).ok_or_else(|| {
                        format!("expected a path string in proc-macros.{key}").into()
                    })
                })
                .collect::<ConfigResult<_>>()
                .map(Some)
        };
        Ok(Self {
            bundles: paths("bundles")?,
            registries: paths("registries")?,
            disable,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, MemorySize)]
pub struct ProcMacroDisable {
    pub package: String,
    pub source: String,
    pub version: String,
    pub kind: String,
    pub export: String,
}

impl ProcMacroDisable {
    fn parse(table: &dyn TableLike) -> ConfigResult<Self> {
        for (key, _) in table.iter() {
            if !matches!(key, "package" | "source" | "version" | "kind" | "export") {
                return Err(format!("unknown proc-macros.disable key {key}").into());
            }
        }
        let string = |key| {
            table
                .get(key)
                .and_then(Item::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("expected a string for proc-macros.disable.{key}"))
        };
        Ok(Self {
            package: string("package")?,
            source: string("source")?,
            version: string("version")?,
            kind: string("kind")?,
            export: string("export")?,
        })
    }
}
