//! Source scanning over the frozen namespace map.
//!
//! DefMap owns module-scope source facts such as local definition names and import path spans. The
//! indexed view interprets those facts as source occurrences without adding cursor APIs to the
//! frozen DefMap transaction.
//!
//! ```text
//! mod model;                       definition: `model`
//! use crate::model::User as Person;
//!     ^^^^^  ^^^^^  ^^^^    ^^^^^ one path-prefix occurrence per segment, plus the alias
//! ```

use anyhow::Context as _;
use rg_def_map::{DefMapQuery, DefMapView, ModuleOrigin, SourceOccurrenceLocation};
use rg_ir_model::{
    CrateRef, DefId, DefMapRef, FileId, LocalDefRef, ModuleId, ModuleRef, Path, Span,
};
use rg_semantic_ir::target_declarations;

use crate::IndexedViewDb;

/// One module-scope source node that can become an indexed occurrence.
///
/// Imports retain a path prefix for each written segment. Resolving `model` in
/// `crate::model::User` must not accidentally resolve the complete `User` path instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DefinitionSourceCandidate {
    Def {
        def: DefId,
        file_id: FileId,
        location: SourceOccurrenceLocation,
    },
    MacroUse {
        def: DefId,
        file_id: FileId,
        location: SourceOccurrenceLocation,
    },
    UsePath {
        module: ModuleRef,
        path: Path,
        file_id: FileId,
        location: SourceOccurrenceLocation,
    },
    ImportAlias {
        module: ModuleRef,
        path: Path,
        file_id: FileId,
        location: SourceOccurrenceLocation,
    },
}

/// Scans module declarations, item names, and import path segments owned by DefMap.
///
/// Point mode filters every source span against one cursor offset. Crate mode emits the same
/// candidate vocabulary for all matching files, which keeps go-to-definition and project-wide
/// references on one source interpretation.
pub(crate) struct DefinitionSourceScanner<'txn, 'db> {
    db: &'txn IndexedViewDb<'db>,
    crate_ref: CrateRef,
    file_id: Option<FileId>,
    offset: Option<u32>,
}

impl<'txn, 'db> DefinitionSourceScanner<'txn, 'db> {
    pub(crate) fn at(
        db: &'txn IndexedViewDb<'db>,
        crate_ref: CrateRef,
        file_id: FileId,
        offset: u32,
    ) -> Self {
        Self {
            db,
            crate_ref,
            file_id: Some(file_id),
            offset: Some(offset),
        }
    }

    pub(crate) fn in_crate(
        db: &'txn IndexedViewDb<'db>,
        crate_ref: CrateRef,
        file_id: Option<FileId>,
    ) -> Self {
        Self {
            db,
            crate_ref,
            file_id,
            offset: None,
        }
    }

    /// Collects declarations first, followed by every written import segment and alias.
    #[rg_std::cancelable("definition shard", token = self.db)]
    pub(crate) fn scan(&self) -> anyhow::Result<Vec<DefinitionSourceCandidate>> {
        let mut candidates = Vec::new();
        let Some(def_map) = self.db.def_map.definitions(self.crate_ref)? else {
            return Ok(candidates);
        };

        self.push_module_candidates(def_map, &mut candidates)
            .context("scan declaration candidates")?;
        self.push_local_def_candidates(def_map, &mut candidates)
            .context("scan declaration candidates")?;
        self.push_import_candidates(def_map, &mut candidates)
            .context("scan declaration candidates")?;
        Ok(candidates)
    }

    fn push_module_candidates(
        &self,
        def_map: DefMapView<'_>,
        candidates: &mut Vec<DefinitionSourceCandidate>,
    ) -> anyhow::Result<()> {
        for (module_idx, module) in def_map.modules()?.iter().enumerate() {
            rg_std::check_cancel!(self.db, "definition scan");
            let module_ref = ModuleRef {
                origin: DefMapRef::Crate(self.crate_ref),
                module: ModuleId(module_idx),
            };
            let declaration_source = match module.origin {
                ModuleOrigin::Root { .. } | ModuleOrigin::Synthetic { .. } => continue,
                ModuleOrigin::Inline {
                    declaration_source, ..
                }
                | ModuleOrigin::OutOfLine {
                    declaration_source, ..
                } => declaration_source,
            };
            if !self.file_matches(declaration_source.file_id) {
                continue;
            }

            let Some(span) = module.name_location else {
                continue;
            };
            let locations = self
                .db
                .declaration_source(module_ref.origin, declaration_source)?;
            let Some(location) = locations.exact_occurrence(Some(span)) else {
                continue;
            };
            if self.offset_matches(location.span()) {
                candidates.push(DefinitionSourceCandidate::Def {
                    def: DefId::Module(module_ref),
                    file_id: declaration_source.file_id,
                    location,
                });
            }
        }
        Ok(())
    }

    fn push_local_def_candidates(
        &self,
        def_map: DefMapView<'_>,
        candidates: &mut Vec<DefinitionSourceCandidate>,
    ) -> anyhow::Result<()> {
        for (local_def_id, local_def) in def_map.local_defs(self.file_id)? {
            rg_std::check_cancel!(self.db, "definition scan");
            let local_def_ref = LocalDefRef {
                origin: DefMapRef::Crate(self.crate_ref),
                local_def: local_def_id,
            };

            let locations = self
                .db
                .declaration_source(local_def_ref.origin, local_def.source)?;
            let Some(location) = locations.exact_occurrence(local_def.name_location) else {
                continue;
            };
            if self.offset_matches(location.span()) {
                candidates.push(DefinitionSourceCandidate::Def {
                    def: DefId::Local(local_def_ref),
                    file_id: local_def.file_id,
                    location,
                });
            }
        }
        Ok(())
    }

    fn push_import_candidates(
        &self,
        def_map: DefMapView<'_>,
        candidates: &mut Vec<DefinitionSourceCandidate>,
    ) -> anyhow::Result<()> {
        for (_, import) in def_map.imports(self.file_id)? {
            rg_std::check_cancel!(self.db, "definition scan");

            let module = ModuleRef {
                origin: DefMapRef::Crate(self.crate_ref),
                module: import.module,
            };
            let Some(prefixes) = import.path.prefixes_with_locations() else {
                continue;
            };
            let locations = self.db.declaration_source(module.origin, import.source)?;
            for (path, span) in prefixes {
                let Some(location) = locations.exact_occurrence(Some(span)) else {
                    continue;
                };
                if self.offset_matches(location.span()) {
                    candidates.push(DefinitionSourceCandidate::UsePath {
                        module,
                        path,
                        file_id: import.source.file_id,
                        location,
                    });
                }
            }

            if let Some(location) = locations.exact_occurrence(import.alias_location)
                && self.offset_matches(location.span())
            {
                candidates.push(DefinitionSourceCandidate::ImportAlias {
                    module,
                    path: import.path.semantic().clone(),
                    file_id: import.source.file_id,
                    location,
                });
            }
        }
        // In `#[macro_use(pick)] extern crate dep as _;`, the selector refers to
        // dep's export even when a different pick! wins at a call in this module.
        let scopes = target_declarations(self.db.queries, self.crate_ref)?
            .macro_scopes
            .value_ref(self.db.queries)?;
        let definitions = DefMapQuery::new(self.db);
        let resolver = definitions.name_resolver();
        for import in &scopes.macro_use_imports {
            let file_id = import.source.file_id;
            let Some(names) = &import.selector.names else {
                continue;
            };
            if !self.file_matches(file_id) {
                continue;
            }
            let module = ModuleRef::krate(self.crate_ref, import.module);
            let locations = self.db.declaration_source(module.origin, import.source)?;
            for (name, id) in names {
                if let Some(location) = locations.exact_occurrence(Some(*id))
                    && self.offset_matches(location.span())
                    && let Some(binding) =
                        resolver.visible_macro_binding(module, import.source_module, name)?
                {
                    candidates.push(DefinitionSourceCandidate::MacroUse {
                        def: binding.def,
                        file_id,
                        location,
                    });
                }
            }
        }
        Ok(())
    }

    fn file_matches(&self, file_id: FileId) -> bool {
        self.file_id.is_none_or(|selected| selected == file_id)
    }

    fn offset_matches(&self, span: Span) -> bool {
        self.offset.is_none_or(|offset| span.touches(offset))
    }
}
