use std::{
    collections::HashSet,
    path::{Path, PathBuf},
    sync::Mutex,
};

use rg_lsp_proto::{ObservedFile, is_rust_or_cargo_file};
use rg_source::SourcePathObserver;

/// Saved and editor views can discover the same file many times. Keep the subscription
/// for the engine's lifetime so opening another editor view never leaves a gap.
#[derive(Debug, Default)]
pub(super) struct ObservedFiles(Mutex<Subscriptions>);

impl ObservedFiles {
    pub(super) fn take_pending(&self) -> Vec<ObservedFile> {
        std::mem::take(
            &mut self
                .0
                .lock()
                .expect("observed files mutex should not be poisoned")
                .pending,
        )
    }
}

impl SourcePathObserver for ObservedFiles {
    fn observe(&self, path: &Path) {
        // The JSON transport cannot carry a non-UTF-8 path. Skip that path so the
        // rest of the batch still reaches the server.
        if is_rust_or_cargo_file(path) || path.to_str().is_none() {
            return;
        }
        let mut files = self
            .0
            .lock()
            .expect("observed files mutex should not be poisoned");
        if files.seen.insert(path.to_owned()) {
            files.pending.push(ObservedFile::capture(path));
        }
    }
}

#[derive(Debug, Default)]
struct Subscriptions {
    seen: HashSet<PathBuf>,
    pending: Vec<ObservedFile>,
}
