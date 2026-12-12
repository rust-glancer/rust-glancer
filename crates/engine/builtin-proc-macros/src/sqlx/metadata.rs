use std::{path::Path, sync::Arc};

use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest as _, Sha256};

use crate::BuiltinError;

#[derive(Clone, Copy, Deserialize)]
pub(super) enum Database {
    #[serde(rename = "SQLite")]
    Sqlite,
    #[serde(rename = "PostgreSQL")]
    Postgres,
    #[serde(rename = "MySQL")]
    MySql,
}

#[derive(Deserialize)]
pub(super) struct Columns {
    pub(super) columns: Vec<Column>,
    /// One flag per column, in the same order. A JSON `null` tells us SQLx
    /// could not rule out `NULL`, so the Rust field is optional.
    pub(super) nullable: Vec<Option<bool>>,
}

#[derive(Deserialize)]
pub(super) struct Column {
    pub(super) name: String,
    /// The database determines the layout. SQLite uses names like `"Integer"`,
    /// while MySQL also needs flags such as `UNSIGNED`.
    pub(super) type_info: Value,
}

#[derive(Deserialize)]
pub(super) struct OfflineDescription {
    #[serde(rename = "db_name")]
    pub(super) database: Database,
    query: String,
    hash: String,
    pub(super) describe: Columns,
}

impl OfflineDescription {
    /// Look up the exact SQL text, including whitespace. The calling package
    /// gets first use of its own `.sqlx` directory, with the workspace's cache
    /// as a fallback if that file is absent.
    pub(super) fn load(
        sql: &str,
        package_root: &Path,
        workspace_root: &Path,
        mut read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> Result<Self, BuiltinError> {
        let hash = hex::encode(Sha256::digest(sql));
        let name = format!("query-{hash}.json");
        let mut contents =
            read(&package_root.join(".sqlx").join(&name)).map_err(BuiltinError::Read)?;
        if contents.is_none() && package_root != workspace_root {
            contents =
                read(&workspace_root.join(".sqlx").join(name)).map_err(BuiltinError::Read)?;
        }
        let contents = contents.ok_or(BuiltinError::MissingInput)?;
        let saved =
            serde_json::from_str::<Self>(&contents).map_err(|_| BuiltinError::Unsupported)?;
        if saved.hash != hash || saved.query != sql {
            return Err(BuiltinError::Unsupported);
        }
        Ok(saved)
    }
}
