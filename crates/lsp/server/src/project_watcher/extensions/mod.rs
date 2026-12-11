//! Extra saved inputs that share the workspace's recursive watch.
//!
//! Each extension classifies paths relative to the workspace root. It can recognize a directory
//! created after startup or a file that has already been deleted, so matching uses the event path.

use std::path::Path;

use crate::project_watcher::WatchedInput;

mod pest;
mod sqlx;

type WatcherExtension = fn(&Path) -> Option<WatchedInput>;

const EXTENSIONS: &[WatcherExtension] = &[sqlx::classify, pest::classify];

pub(super) fn classify(path: &Path) -> Option<WatchedInput> {
    EXTENSIONS.iter().find_map(|extension| extension(path))
}
