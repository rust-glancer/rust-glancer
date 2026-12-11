use std::{path::Path, sync::Arc};

use serde::Deserialize;
use sha2::{Digest as _, Sha256};

use super::input::Query;

#[derive(Deserialize)]
struct OfflineQuery {
    db_name: String,
    query: String,
    hash: String,
    describe: SqliteDescription,
}

/// The part of the offline description needed to construct the result row.
#[derive(Deserialize)]
pub(super) struct SqliteDescription {
    pub(super) columns: Vec<Column>,
    /// One flag per column, in the same order. JSON `null` means SQLx
    /// could not tell whether the column can contain `NULL`. We give those
    /// columns an `Option` field too.
    pub(super) nullable: Vec<Option<bool>>,
}

#[derive(Deserialize)]
pub(super) struct Column {
    pub(super) name: String,
    pub(super) type_info: SqliteType,
}

#[derive(Deserialize)]
pub(super) enum SqliteType {
    Bool,
    Int4,
    Integer,
    Float,
    Text,
    Blob,
    #[serde(other)]
    Unsupported,
}

impl SqliteDescription {
    /// SQLx hashes the exact SQL text, including its whitespace, to name the
    /// cache entry. Look in the calling package's `.sqlx` first. If the file
    /// is missing or unreadable, try the workspace's `.sqlx` directory.
    pub(super) fn load(
        query: &Query,
        package_root: &Path,
        workspace_root: &Path,
        mut read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> anyhow::Result<Option<Self>> {
        let hash = hex::encode(Sha256::digest(query.text()));
        let name = format!("query-{hash}.json");
        let mut contents = read(&package_root.join(".sqlx").join(&name))?;
        if contents.is_none() && package_root != workspace_root {
            contents = read(&workspace_root.join(".sqlx").join(name))?;
        }
        let Some(contents) = contents else {
            return Ok(None);
        };
        let Ok(saved) = serde_json::from_str::<OfflineQuery>(&contents) else {
            return Ok(None);
        };
        if saved.db_name != "SQLite" || saved.hash != hash || saved.query != query.text() {
            return Ok(None);
        }
        Ok(Some(saved.describe))
    }
}
