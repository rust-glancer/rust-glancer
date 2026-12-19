//! Shared read handle for indexed-data views.

use std::sync::Arc;

use anyhow::Context as _;
use rg_body_ir::{BodyReader, DeclarationSourceView};
use rg_def_map::{
    DefMap, DefMapSource, DefMapView, DefinitionReader, ExpanderInputNote, ItemSource,
};
use rg_ir_model::{
    CrateRef, DefMapRef, FileId, ItemStoreRef, LocalDefRef, ModuleRef, PackageSlot,
    SemanticItemRef, SourceId, Span,
};
use rg_item_tree::{TestModules, target_sources, test_modules};
use rg_parse::SourceReader;
use rg_semantic_ir::{
    AssociatedItemStore, ItemLookupQuery, ItemMacroCopyIndex, ItemReader, ItemSourceView,
    SemanticItemSource, SemanticItemView, SourceSelection,
};
use rg_source::{QueryContext, ReadError};
use rg_std::{Cancelable, CancellationToken, Cancelled, UniqueVec};
use rg_syntax::{Parse, SourceFile};
use rg_text::RustEdition;
use rg_workspace::{CrateConfig, PackageInput};

/// Read-only database handle used by all indexed-data views.
///
/// Shares declaration, body, and source readers across the views used by a query.
#[derive(Debug, Clone)]
pub struct IndexedViewDb<'db> {
    pub(crate) def_map: DefinitionReader<'db>,
    pub(crate) semantic_ir: ItemReader<'db>,
    pub(crate) body_ir: BodyReader<'db>,
    pub(crate) queries: &'db QueryContext<'db>,
    cancellation: CancellationToken,
}

impl Cancelable for IndexedViewDb<'_> {
    fn check_cancelled(&self, checkpoint: &'static str) -> Result<(), Cancelled> {
        Cancelable::check_cancelled(&self.cancellation, checkpoint)
    }
}

impl<'db> IndexedViewDb<'db> {
    /// Open the source owner before interpreting any occurrence IDs.
    pub(crate) fn declaration_source(
        &self,
        origin: DefMapRef,
        source: ItemSource,
    ) -> Result<DeclarationSourceView<'_>, ReadError> {
        self.body_ir
            .declaration_source(origin.origin_crate(), source)
    }

    pub(crate) fn source_span(
        &self,
        origin: DefMapRef,
        source: ItemSource,
        occurrence: SourceId,
    ) -> Result<Span, ReadError> {
        self.body_ir
            .declaration_location(origin.origin_crate(), source, occurrence)
            .map(|location| location.span)
    }

    /// Read the full range of the item, including its attributes. A function stores its location
    /// with its signature, while items like structs and impls keep theirs in DefMap. Either
    /// location needs the declaration's source table to recover the byte range.
    pub(crate) fn item_span(
        &self,
        item: SemanticItemView<'_>,
        definitions: DefMapView<'_>,
    ) -> Result<Option<Span>, ReadError> {
        let location = if let Some(location) = item.location() {
            Some(location)
        } else if let Some(local) = item.local_def() {
            definitions
                .local_def(local.local_def)?
                .map(|data| data.location)
        } else if let Some(local) = item.local_impl() {
            definitions
                .local_impl(local.local_impl)?
                .map(|data| data.location)
        } else {
            None
        };
        location
            .map(|location| self.source_span(item.item().origin(), item.source(), location))
            .transpose()
    }

    pub fn new(
        queries: &'db QueryContext<'db>,
        def_map: DefinitionReader<'db>,
        semantic_ir: ItemReader<'db>,
        body_ir: BodyReader<'db>,
        cancellation: CancellationToken,
    ) -> Self {
        Self {
            def_map,
            semantic_ir,
            body_ir,
            queries,
            cancellation,
        }
    }

    pub(crate) fn has_expanders(&self, krate: CrateRef) -> Result<bool, ReadError> {
        PackageInput::at(krate.package)
            .expanders_in_dependencies(self.queries)
            .map_err(ReadError::Query)
    }

    pub(crate) fn expander_notes_at(
        &self,
        krate: CrateRef,
        file: FileId,
        offset: u32,
    ) -> anyhow::Result<Vec<&'db ExpanderInputNote>> {
        let mut notes = Vec::new();
        for store in ItemSourceView::expander_input_stores(
            self.queries,
            krate,
            SourceSelection::at(file, offset),
        )? {
            notes.extend(store.expander_notes_at(self.queries, file, offset)?);
        }
        Ok(notes)
    }

    pub fn sources(&self) -> SourceReader<'db> {
        SourceReader::new(self.queries)
    }

    pub fn target_root(&self, krate: CrateRef) -> anyhow::Result<FileId> {
        Ok(target_sources(self.queries, krate)?.root)
    }

    /// Written modules include test-only sources outside the active semantic configuration.
    pub fn test_modules(&self, krate: CrateRef) -> anyhow::Result<&'db TestModules> {
        Ok(test_modules(self.queries, krate)?)
    }

    pub(crate) fn crate_config(&self, krate: CrateRef) -> anyhow::Result<CrateConfig> {
        Ok(CrateConfig::read(self.queries, krate)?)
    }

    /// Share the captured syntax with body providers in this operation.
    pub(crate) fn source_syntax(
        &self,
        krate: CrateRef,
        file: FileId,
    ) -> anyhow::Result<Arc<Parse<SourceFile>>> {
        Ok(SourceReader::new(self.queries).syntax(file, self.crate_edition(krate)?)?)
    }

    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    pub(crate) fn definitions_for_origin(
        &self,
        origin: DefMapRef,
    ) -> Result<Option<DefMapView<'_>>, ReadError> {
        match origin {
            DefMapRef::Crate(crate_ref) => self.def_map.definitions(crate_ref),
            DefMapRef::Body(body_ref) => self
                .body_ir
                .body_def_map(body_ref)
                .map(|map| map.map(DefMap::view)),
        }
    }

    /// Assemble the declarations visible from one crate without copying dependency indexes.
    ///
    /// Only small visibility and language-item facts are acquired here. Individual candidate
    /// questions demand their own answers through the same operation.
    pub(crate) fn item_lookup_query(
        &self,
        use_site: CrateRef,
    ) -> anyhow::Result<ItemLookupQuery<'_>> {
        ItemLookupQuery::build_from(self.semantic_ir, use_site, &self.cancellation)
            .context("assemble visible semantic item indexes")
    }

    /// A target root or out-of-line module owns the file containing its definition.
    pub fn file_module(
        &self,
        crate_ref: CrateRef,
        file: FileId,
    ) -> anyhow::Result<Option<ModuleRef>> {
        self.def_map
            .module_for_inline_path(crate_ref, file, &[] as &[String])
            .context("read module for file")
    }

    /// Returns the edition whose syntax rules apply at a crate_ref use site.
    pub fn crate_edition(&self, crate_ref: CrateRef) -> anyhow::Result<RustEdition> {
        Ok(PackageInput::at(crate_ref.package).edition(self.queries)?)
    }

    pub(crate) fn package_name(&self, package: PackageSlot) -> anyhow::Result<String> {
        Ok(PackageInput::at(package).name(self.queries)?)
    }

    /// Returns the edition whose syntax rules apply to declarations owned by this origin.
    pub fn origin_edition(&self, origin: DefMapRef) -> anyhow::Result<RustEdition> {
        self.crate_edition(origin.origin_crate())
    }

    pub(crate) fn item_macro_copy_index(&self) -> ItemMacroCopyIndex<'db> {
        ItemMacroCopyIndex::new(self.queries)
    }
}

impl<'a, 'db> SemanticItemSource<'a> for &'a IndexedViewDb<'db> {
    fn item_lookup_for_crate(
        &self,
        krate: CrateRef,
    ) -> Result<Option<ItemLookupQuery<'a>>, ReadError> {
        (&self.semantic_ir).item_lookup_for_crate(krate)
    }

    fn associated_items(
        &self,
        store: ItemStoreRef,
    ) -> Result<Option<&'a AssociatedItemStore>, ReadError> {
        match store.origin {
            DefMapRef::Crate(_) => self.semantic_ir.associated_items(store),
            DefMapRef::Body(_) => (&self.body_ir).associated_items(store),
        }
    }

    fn item(&self, item: SemanticItemRef) -> Result<Option<SemanticItemView<'a>>, ReadError> {
        match item.origin() {
            DefMapRef::Crate(_) => self.semantic_ir.item(item),
            DefMapRef::Body(_) => (&self.body_ir).item(item),
        }
    }

    fn item_for_local_def(
        &self,
        definition: LocalDefRef,
    ) -> Result<Option<SemanticItemRef>, ReadError> {
        match definition.origin {
            DefMapRef::Crate(_) => self.semantic_ir.item_for_local_def(definition),
            DefMapRef::Body(_) => (&self.body_ir).item_for_local_def(definition),
        }
    }

    fn source_items(
        &self,
        origin: DefMapRef,
        selection: SourceSelection,
    ) -> Result<Vec<SemanticItemView<'a>>, ReadError> {
        match origin {
            DefMapRef::Crate(_) => self.semantic_ir.source_items(origin, selection),
            DefMapRef::Body(_) => (&self.body_ir).source_items(origin, selection),
        }
    }

    fn scope_items(&self, origin: DefMapRef) -> Result<Vec<SemanticItemView<'a>>, ReadError> {
        match origin {
            DefMapRef::Crate(_) => self.semantic_ir.scope_items(origin),
            DefMapRef::Body(_) => (&self.body_ir).scope_items(origin),
        }
    }

    fn all_items(&self, origin: DefMapRef) -> Result<Vec<SemanticItemView<'a>>, ReadError> {
        match origin {
            DefMapRef::Crate(_) => self.semantic_ir.all_items(origin),
            DefMapRef::Body(_) => (&self.body_ir).all_items(origin),
        }
    }
}

impl DefMapSource for &IndexedViewDb<'_> {
    fn definitions_for_origin(
        &self,
        origin: DefMapRef,
    ) -> Result<Option<DefMapView<'_>>, ReadError> {
        IndexedViewDb::definitions_for_origin(self, origin)
    }

    fn crate_is_proc_macro(&self, crate_ref: CrateRef) -> Result<bool, ReadError> {
        self.def_map.crate_is_proc_macro(crate_ref)
    }

    fn target_pointer_width(&self, crate_ref: CrateRef) -> Result<Option<u32>, ReadError> {
        self.def_map.target_pointer_width(crate_ref)
    }

    fn extern_root(&self, crate_ref: CrateRef, name: &str) -> Result<Option<ModuleRef>, ReadError> {
        self.def_map.extern_root(crate_ref, name)
    }

    fn extern_roots(&self, crate_ref: CrateRef) -> Result<Vec<(String, ModuleRef)>, ReadError> {
        self.def_map.extern_roots(crate_ref)
    }

    fn prelude_module(&self, crate_ref: CrateRef) -> Result<Option<ModuleRef>, ReadError> {
        self.def_map.prelude_module(crate_ref)
    }

    fn item_lookup_dependencies(
        &self,
        crate_ref: CrateRef,
    ) -> Result<UniqueVec<CrateRef>, ReadError> {
        self.def_map.item_lookup_dependencies(crate_ref)
    }

    fn root_module(&self, crate_ref: CrateRef) -> Result<Option<ModuleRef>, ReadError> {
        self.def_map.root_module(crate_ref)
    }
}
