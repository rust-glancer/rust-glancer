//! Files discovered by analysis can have any name, can be ignored by Git and might
//! not exist yet. Keep their identities separately from the workspace directory walk.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound,
    path::Path,
    sync::{Arc, RwLock},
};

use rg_lsp_proto::{FileIdentity, ObservedFile};
use rg_std::NormalizedPathBuf;

use super::WorkspaceWatcher;
use crate::engine_registry::routing::EngineId;

#[derive(Debug, Clone, Default)]
pub(crate) struct FileDependencies {
    roots: Arc<[NormalizedPathBuf]>,
    files: Arc<RwLock<BTreeMap<NormalizedPathBuf, Dependency>>>,
}

impl FileDependencies {
    pub(crate) fn new(roots: &[NormalizedPathBuf]) -> Self {
        Self {
            roots: roots.into(),
            ..Self::default()
        }
    }

    /// Compare with disk while registering the path. Earlier writes are visible in the
    /// comparison and later writes will reach the watcher even if indexing took a while.
    pub(crate) fn register(
        &self,
        owner: EngineId,
        files: Vec<ObservedFile>,
    ) -> Vec<NormalizedPathBuf> {
        let mut changed = Vec::new();
        for file in files {
            let Ok(path) = NormalizedPathBuf::from_absolute(file.path) else {
                continue;
            };
            if !self
                .roots
                .iter()
                .any(|root| WorkspaceWatcher::included_path(root.as_path(), path.as_path()))
            {
                continue;
            }
            let mut dependencies = self
                .files
                .write()
                .expect("file dependencies lock should not be poisoned");
            let current = FileIdentity::read(path.as_path());
            dependencies
                .entry(path.clone())
                .or_insert_with(|| Dependency {
                    owners: BTreeSet::new(),
                    identity: current,
                })
                .owners
                .insert(owner);
            if current != file.identity {
                changed.push(path);
            }
        }
        changed
    }

    pub(crate) fn remove_engine(&self, owner: EngineId) {
        self.files
            .write()
            .expect("file dependencies lock should not be poisoned")
            .retain(|_, file| {
                file.owners.remove(&owner);
                !file.owners.is_empty()
            });
    }

    pub(crate) fn owners(&self, path: &Path) -> Vec<EngineId> {
        self.files
            .read()
            .expect("file dependencies lock should not be poisoned")
            .get(path)
            .map(|file| file.owners.iter().copied().collect())
            .unwrap_or_default()
    }

    /// Paths sort by component. The first key at or after a directory tells us if it
    /// has a watched descendant, without checking each dependency for every event.
    pub(super) fn contains_or_parent(&self, path: &Path) -> bool {
        self.files
            .read()
            .expect("file dependencies lock should not be poisoned")
            .range::<Path, _>((Bound::Included(path), Bound::Unbounded))
            .next()
            .is_some_and(|(key, _)| key.as_path().starts_with(path))
    }

    /// A directory can be replaced in one operation. Check the files below it directly,
    /// just as we do for the entire root after the native watcher reports missed events.
    pub(super) fn refresh(&self, path: &Path, changed: &mut BTreeSet<NormalizedPathBuf>) {
        let mut files = self
            .files
            .write()
            .expect("file dependencies lock should not be poisoned");
        for (key, file) in files.range_mut::<Path, _>((Bound::Included(path), Bound::Unbounded)) {
            if !key.as_path().starts_with(path) {
                break;
            }
            let identity = FileIdentity::read(key.as_path());
            if identity != file.identity {
                file.identity = identity;
                changed.insert(key.clone());
            }
        }
    }
}

#[derive(Debug)]
struct Dependency {
    owners: BTreeSet<EngineId>,
    identity: Option<FileIdentity>,
}
