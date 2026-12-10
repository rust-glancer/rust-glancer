//! References declared by an expander on the tokens it reads.

use rg_def_map::{DefMapQuery, ExpanderReadTarget, NamespaceSet};
use rg_ir_model::{BodyBindingRef, BodyKey, CrateRef, FileId, ModuleRef, identity::DeclarationRef};
use rg_semantic_ir::{ItemSourceView, SourceSelection};

use super::{
    IndexedSourceOccurrence, SourceOccurrenceView,
    scan::{BodyCursorScanner, BodySourceCandidate},
};
use crate::lookup::resolution::ResolutionView;

impl SourceOccurrenceView<'_, '_> {
    pub(super) fn expander_occurrences(
        &self,
        krate: CrateRef,
        selection: SourceSelection,
    ) -> anyhow::Result<Vec<IndexedSourceOccurrence>> {
        if !self.db.has_expanders(krate)? {
            return Ok(Vec::new());
        }
        let db = self.db.queries;
        let defs = DefMapQuery::new(&self.db.def_map);
        let resolver = defs.name_resolver();
        let resolution = ResolutionView::new(self.db);
        let mut occurrences = Vec::new();
        for store in ItemSourceView::expander_input_stores(db, krate, selection)? {
            for read in store.expander_reads(db, selection.file())? {
                // The selection opens the surrounding stores. A read still has to touch the
                // requested range, or contain the cursor when there is a single offset.
                let selected = match selection {
                    SourceSelection::Written { offset, .. }
                    | SourceSelection::AllAt { offset, .. } => read.span.contains(offset),
                    SourceSelection::WrittenRange { range, .. } => read.span.touches_span(range),
                    SourceSelection::AllInFile(_) | SourceSelection::All => true,
                };
                if !selected {
                    continue;
                }
                let module = ModuleRef::krate(krate, read.module);
                let target = match &read.target {
                    ExpanderReadTarget::Parameter { declaration } => {
                        self.resolve_expander_parameter(krate, read.file, declaration.start, None)?
                    }
                    ExpanderReadTarget::Module(path) => resolver
                        .import_module(module, path)?
                        .map(DeclarationRef::module),
                    ExpanderReadTarget::Type(path) => {
                        resolution.declaration_for_module_path(module, path, NamespaceSet::TYPES)?
                    }
                    ExpanderReadTarget::Value(path) => resolution.declaration_for_module_path(
                        module,
                        path,
                        NamespaceSet::VALUES,
                    )?,
                };
                if let Some(target) = target {
                    occurrences.push(IndexedSourceOccurrence::expander_read(krate, read, target));
                }
            }
        }
        Ok(occurrences)
    }

    /// An item-level read can refer into this body through a parameter, as in `#[trace(skip(x))]`.
    /// The body key gives us the function's store and distinguishes bindings that share a span.
    pub(super) fn expander_occurrences_in_body(
        &self,
        owner: BodyKey,
    ) -> anyhow::Result<Vec<IndexedSourceOccurrence>> {
        if !self.db.has_expanders(owner.krate)? {
            return Ok(Vec::new());
        }
        let db = self.db.queries;
        let Some(body_owner) = rg_semantic_ir::body_owner(db, owner)? else {
            return Ok(Vec::new());
        };
        let body_span = self
            .db
            .body_ir
            .declaration_location(owner.krate, body_owner.source, body_owner.location)?
            .span;
        let store = ItemSourceView::expander_input_store(db, owner.krate, owner.owner.store())?;
        let mut occurrences = Vec::new();
        for read in store.expander_reads(db, Some(body_owner.file))? {
            if let ExpanderReadTarget::Parameter { declaration } = read.target
                && body_span.contains_span(declaration)
                && let Some(target) = self.resolve_expander_parameter(
                    owner.krate,
                    read.file,
                    declaration.start,
                    Some(owner),
                )?
            {
                occurrences.push(IndexedSourceOccurrence::expander_read(
                    owner.krate,
                    read,
                    target,
                ));
            }
        }
        Ok(occurrences)
    }

    fn resolve_expander_parameter(
        &self,
        krate: CrateRef,
        file: FileId,
        offset: u32,
        owner: Option<BodyKey>,
    ) -> anyhow::Result<Option<DeclarationRef>> {
        let candidates = BodyCursorScanner::new(self.db, krate, file, offset).scan()?;
        for candidate in candidates {
            if let BodySourceCandidate::Binding { body, binding, .. } = candidate
                && owner.is_none_or(|owner| owner == body.key())
            {
                return Ok(Some(DeclarationRef::body_binding(BodyBindingRef {
                    body,
                    binding,
                })));
            }
        }
        Ok(None)
    }
}
