use std::{ffi::OsStr, path::Path};

use crate::project_watcher::WatchedInput;

pub(super) fn classify(path: &Path) -> Option<WatchedInput> {
    (path.extension() == Some(OsStr::new("pest"))).then_some(WatchedInput::File)
}
