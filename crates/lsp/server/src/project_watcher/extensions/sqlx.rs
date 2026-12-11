use std::{ffi::OsStr, path::Path};

use crate::project_watcher::WatchedInput;

const CACHE_DIRECTORY: &str = ".sqlx";

pub(super) fn classify(path: &Path) -> Option<WatchedInput> {
    if path.extension() == Some(OsStr::new("sql")) {
        return Some(WatchedInput::File);
    }

    // SQLx accepts caches at the package and workspace roots. A cache directory event
    // can stand for a whole replacement, and individual entries may be gitignored.
    let is_cache_dir = |dir: &Path| dir.file_name() == Some(OsStr::new(CACHE_DIRECTORY));
    let is_cache_file = path.parent().is_some_and(is_cache_dir)
        && path.extension() == Some(OsStr::new("json"))
        && path
            .file_stem()
            .and_then(OsStr::to_str)
            .is_some_and(|stem| stem.starts_with("query-"));
    (is_cache_dir(path) || is_cache_file).then_some(WatchedInput::ChangeHint)
}
