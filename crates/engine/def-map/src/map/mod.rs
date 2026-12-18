//! Namespaces for crate modules and body-local item scopes.
//!
//! Collection builds these namespaces while resolving imports and macros. After freezing,
//! `DefMapView` lets readers use the owned map or its separately stored parts.

mod read;

use std::{collections::HashMap, convert::Infallible, mem};

use rg_arena::Arena;
use rg_ir_model::{
    DefId, DefMapRef, FileId, ImportId, LocalDefId, LocalDefRef, LocalEnumVariantId, LocalImplId,
    LocalImplRef, ModuleId, ModuleRef,
};
use rg_item_tree::{EnumItem, FieldList, ItemKind, ItemNode, VisibilityLevel};
use rg_std::{MemoryRecorder, MemorySize, Shrink};
use rg_text::{Name, identifier_text};
use wincode::{SchemaRead, SchemaWrite};

pub use self::read::{DefMapView, StoredDefMap};
use crate::{
    ItemScope, ItemSource, ModuleDocumentation,
    binding::{NameBinding, NameBindingProvenance, Namespace, NamespaceSet, PerNs, Visibility},
    import::ImportData,
    item_scope::ItemScopeBuilder,
    local::{
        LocalDefData, LocalDefKind, LocalEnumVariantData, LocalEnumVariantEntry, LocalImplData,
    },
    macro_definition::MacroDefinitionData,
    module::{ModuleBuilder, ModuleData},
};

#[derive(Debug, Default, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
struct DefMapData {
    scopes: Arena<ModuleId, ItemScope>,
    docs: Arena<ModuleId, Option<ModuleDocumentation>>,
    modules: Arena<ModuleId, ModuleData>,
    local_defs: Arena<LocalDefId, LocalDefData>,
    local_enum_variants: Arena<LocalEnumVariantId, LocalEnumVariantData>,
    macro_definitions: HashMap<LocalDefId, MacroDefinitionData>,
    /// Sparse ownership for declarations collected through an extern block.
    foreign_blocks: HashMap<LocalDefId, ItemSource>,
    local_impls: Arena<LocalImplId, LocalImplData>,
    imports: Arena<ImportId, ImportData>,
}

/// Collects declarations and import results before producing a frozen DefMap.
///
/// Collectors add modules, items, and direct bindings here. Import resolution retains those
/// bindings and adds imported answers to the same scope.
///
/// Generated syntax belongs to the crate or member expansion that produced it. The DefMap keeps
/// only source references, so freezing this builder does not retain an expansion arena.
#[derive(Debug)]
pub struct DefMapBuilder {
    own_ref: DefMapRef,
    modules: Arena<ModuleId, ModuleBuilder>,
    local_defs: Arena<LocalDefId, LocalDefData>,
    local_enum_variants: Arena<LocalEnumVariantId, LocalEnumVariantData>,
    macro_definitions: HashMap<LocalDefId, MacroDefinitionData>,
    foreign_blocks: HashMap<LocalDefId, ItemSource>,
    local_impls: Arena<LocalImplId, LocalImplData>,
    imports: Arena<ImportId, ImportData>,
}

impl DefMapBuilder {
    pub fn new(own_ref: DefMapRef) -> Self {
        Self {
            own_ref,
            modules: Arena::new(),
            local_defs: Arena::new(),
            local_enum_variants: Arena::new(),
            macro_definitions: HashMap::new(),
            foreign_blocks: HashMap::new(),
            local_impls: Arena::new(),
            imports: Arena::new(),
        }
    }

    pub fn module(&self, module_id: ModuleId) -> Option<&ModuleBuilder> {
        self.modules.get(module_id)
    }

    pub fn module_mut(&mut self, module_id: ModuleId) -> Option<&mut ModuleBuilder> {
        self.modules.get_mut(module_id)
    }

    pub fn module_count(&self) -> usize {
        self.modules.len()
    }

    /// Follow this module up to the root. A sibling can use the same file independently.
    pub(crate) fn module_path_contains_file(&self, module: ModuleId, file: FileId) -> bool {
        std::iter::successors(self.module(module), |m| self.module(m.parent?))
            .flat_map(|m| m.origin.files())
            .any(|id| id == file)
    }

    /// Allocate all construction state for one module under a stable module id.
    pub fn alloc_module(&mut self, module: ModuleBuilder) -> ModuleId {
        self.modules.alloc(module)
    }

    /// Collect a declaration into the scope used by both import and macro lookup.
    ///
    /// Expansion can add a declaration after imports have already populated the scope. Select it
    /// against the existing answer too: a declaration shadows a glob, while equal-priority
    /// conflicts keep the earlier answer.
    pub fn insert_direct_binding(
        &mut self,
        module: ModuleId,
        name: &Name,
        namespace: Namespace,
        binding: NameBinding,
    ) {
        let binding = self
            .module_scope(module)
            .and_then(|scope| scope.binding(name, namespace))
            .map_or(binding, |existing| {
                existing
                    .select(binding, |left, right| {
                        Ok::<_, Infallible>(self.broadest_visibility(left, right))
                    })
                    .expect("local visibility comparison is infallible")
            });
        self.modules
            .get_mut(module)
            .expect("binding module should exist")
            .scope
            .set_binding(name, namespace, binding);
    }

    /// Lend the scope buffer to import resolution; return it before macro lookup or freezing.
    ///
    /// The module keeps its metadata and an empty scope placeholder. Import lookup must use the
    /// collector's overlay until `apply_module_imports` puts the updated buffer back.
    pub fn take_module_scope(&mut self, module: ModuleId) -> ItemScopeBuilder {
        mem::take(
            &mut self
                .modules
                .get_mut(module)
                .expect("import module exists")
                .scope,
        )
    }

    /// Read declarations and retained import answers.
    pub fn module_scope(&self, module: ModuleId) -> Option<&ItemScopeBuilder> {
        self.modules.get(module).map(|module| &module.scope)
    }

    pub(crate) fn module_scope_mut(&mut self, module: ModuleId) -> Option<&mut ItemScopeBuilder> {
        self.modules.get_mut(module).map(|module| &mut module.scope)
    }

    /// Return the scope buffer and its unresolved-import report after import collection.
    /// A glob can resolve to an empty module, so the report can change even without new bindings.
    pub fn apply_module_imports(
        &mut self,
        module: ModuleId,
        scope: ItemScopeBuilder,
        unresolved_imports: Vec<ImportId>,
    ) {
        let module = self
            .modules
            .get_mut(module)
            .expect("import module should exist");
        module.scope = scope;
        module.unresolved_imports = unresolved_imports;
    }

    /// Retain the declaration for semantic lowering and publish any names it introduces.
    pub fn collect_local_def(
        &mut self,
        module: ModuleId,
        item: &ItemNode,
        source: ItemSource,
        provenance: NameBindingProvenance,
    ) -> Option<LocalDefId> {
        let kind = LocalDefKind::from_item_tag(item.kind.tag())?;
        let (name, namespaces) = match &item.kind {
            // `const _` owns an initializer body and introduces no name in its scope.
            ItemKind::Const(declaration) if declaration.is_unnamed => {
                (Name::missing(), NamespaceSet::EMPTY)
            }
            _ => (item.name.clone()?, kind.scope_namespaces(&item.kind)),
        };
        let visibilities =
            self.resolve_local_def_visibilities(module, &item.kind, &item.visibility);
        let local_def = self.alloc_local_def(LocalDefData {
            module,
            name: name.clone(),
            kind,
            namespaces,
            visibility: item.visibility.clone(),
            source,
            file_id: item.file_id,
            name_location: item.name_location,
            location: item.location,
            user_facing_attrs: item.user_facing_attrs,
        });

        let def = DefId::Local(LocalDefRef {
            origin: self.own_ref,
            local_def,
        });
        for namespace in namespaces.iter() {
            self.insert_direct_binding(
                module,
                &name,
                namespace,
                NameBinding::new(def, *visibilities.get(namespace), provenance),
            );
        }
        Some(local_def)
    }

    /// Allocate a declaration and register it with its module. Bindings are added separately.
    pub fn alloc_local_def(&mut self, local_def: LocalDefData) -> LocalDefId {
        let module = local_def.module;
        let id = self.local_defs.alloc(local_def);
        self.module_mut(module)
            .expect("module should exist for local definition")
            .local_defs
            .push(id);
        id
    }

    pub fn alloc_local_enum_variant(
        &mut self,
        local_enum_variant: LocalEnumVariantData,
    ) -> LocalEnumVariantId {
        self.local_enum_variants.alloc(local_enum_variant)
    }

    /// Retain the variants needed by qualified paths and imports before semantic item lowering.
    pub fn alloc_local_enum_variants(
        &mut self,
        module: ModuleId,
        enum_def: LocalDefId,
        enum_item: &EnumItem,
        visibility: Visibility,
    ) {
        for (index, variant) in enum_item.variants.iter().enumerate() {
            self.alloc_local_enum_variant(LocalEnumVariantData {
                module,
                enum_def,
                name: variant.name.clone(),
                index,
                namespaces: NamespaceSet::for_field_list(&variant.fields),
                visibility,
                user_facing_attrs: variant.user_facing_attrs,
            });
        }
    }

    pub fn insert_macro_definition(
        &mut self,
        local_def: LocalDefId,
        macro_definition: MacroDefinitionData,
    ) {
        self.macro_definitions.insert(local_def, macro_definition);
    }

    /// Records the extern block that owns one otherwise-ordinary local definition.
    ///
    /// This stays in a sparse map so normal Rust declarations do not pay a per-item memory cost.
    pub fn insert_foreign_block(&mut self, local_def: LocalDefId, block: ItemSource) {
        self.foreign_blocks.insert(local_def, block);
    }

    pub fn alloc_local_impl(&mut self, local_impl: LocalImplData) -> LocalImplId {
        self.local_impls.alloc(local_impl)
    }

    pub fn alloc_import(&mut self, import: ImportData) -> ImportId {
        self.imports.alloc(import)
    }

    /// Resolves source-level visibility into the module identity used by scope lookup.
    ///
    /// Rust only permits `pub(in path)` to name an ancestor of the declaration. Collection has
    /// already built that ancestor chain, so visibility can become semantic before any import or
    /// query observes the binding. An invalid or unresolved restricted path becomes
    /// `Visibility::Invisible` rather than leaking through later lookup.
    pub fn resolve_visibility(&self, owner: ModuleId, visibility: &VisibilityLevel) -> Visibility {
        if matches!(visibility, VisibilityLevel::Public) {
            return Visibility::Public;
        }

        let visible_from = match visibility {
            VisibilityLevel::Private | VisibilityLevel::Self_ => Some(owner),
            VisibilityLevel::Crate => self.root_module(owner),
            VisibilityLevel::Super => self.parent_module(owner),
            VisibilityLevel::Restricted(path) => self.restricted_visibility_owner(owner, path),
            VisibilityLevel::Public => unreachable!("public visibility returned above"),
            VisibilityLevel::Unknown(_) => None,
        };

        let Some(visible_from) = visible_from else {
            return Visibility::Invisible;
        };
        if !self.module_is_descendant_of(owner, visible_from) {
            return Visibility::Invisible;
        }

        Visibility::Module(ModuleRef {
            origin: self.own_ref,
            module: visible_from,
        })
    }

    /// Resolves the visibility carried by each direct namespace binding for a declaration.
    ///
    /// Tuple constructors are visible only where every positional field is visible. Their type
    /// identity keeps the struct declaration's visibility, while unit constructors need no extra
    /// restriction and record structs do not occupy the value namespace at all.
    ///
    /// For `pub struct Id(u8)`, the type slot is public but the value slot is limited to the module
    /// that can see the private field.
    fn resolve_local_def_visibilities(
        &self,
        owner: ModuleId,
        item: &ItemKind,
        visibility: &VisibilityLevel,
    ) -> PerNs<Visibility> {
        let declaration = self.resolve_visibility(owner, visibility);
        let mut visibilities = PerNs::new(declaration, declaration, declaration);

        if let ItemKind::Struct(struct_item) = item
            && let FieldList::Tuple(fields) = &struct_item.fields
        {
            let constructor = fields.iter().fold(declaration, |constructor, field| {
                self.intersect_visibility(
                    constructor,
                    self.resolve_visibility(owner, &field.visibility),
                )
            });
            *visibilities.get_mut(Namespace::Values) = constructor;
        }

        visibilities
    }

    /// Valid restrictions on one module's binding form an ancestor chain. Keep the first region
    /// if incomplete syntax produced unrelated restrictions instead of widening it arbitrarily.
    fn broadest_visibility(&self, left: Visibility, right: Visibility) -> Visibility {
        match (left, right) {
            (Visibility::Public, _) | (_, Visibility::Public) => Visibility::Public,
            (Visibility::Invisible, visibility) | (visibility, Visibility::Invisible) => visibility,
            (Visibility::Module(left), Visibility::Module(right)) => {
                if left.origin == self.own_ref
                    && right.origin == self.own_ref
                    && self.module_is_descendant_of(left.module, right.module)
                {
                    Visibility::Module(right)
                } else {
                    Visibility::Module(left)
                }
            }
        }
    }

    fn intersect_visibility(&self, left: Visibility, right: Visibility) -> Visibility {
        match (left, right) {
            (Visibility::Invisible, _) | (_, Visibility::Invisible) => Visibility::Invisible,
            (Visibility::Public, visibility) | (visibility, Visibility::Public) => visibility,
            (Visibility::Module(left), Visibility::Module(right))
                if left.origin == right.origin =>
            {
                if self.module_is_descendant_of(left.module, right.module) {
                    Visibility::Module(left)
                } else if self.module_is_descendant_of(right.module, left.module) {
                    Visibility::Module(right)
                } else {
                    Visibility::Invisible
                }
            }
            (Visibility::Module(_), Visibility::Module(_)) => Visibility::Invisible,
        }
    }

    fn parent_module(&self, module: ModuleId) -> Option<ModuleId> {
        self.module(module)?.parent
    }

    fn root_module(&self, module: ModuleId) -> Option<ModuleId> {
        let mut current = module;
        while let Some(parent) = self.parent_module(current) {
            current = parent;
        }
        Some(current)
    }

    /// Resolves `crate`, `self`, repeated `super`, and named segments in a restricted visibility.
    /// Raw names compare by semantic spelling, so `r#type` finds a module stored as `type`.
    fn restricted_visibility_owner(&self, owner: ModuleId, path: &str) -> Option<ModuleId> {
        let mut segments = path.split("::").map(str::trim);
        let first = segments.next()?;
        let mut current = match first {
            "crate" => self.root_module(owner)?,
            "self" => owner,
            "super" => self.parent_module(owner)?,
            _ => return None,
        };

        for segment in segments {
            current = match segment {
                "self" => current,
                "super" => self.parent_module(current)?,
                "crate" | "" => return None,
                name => self
                    .module(current)?
                    .children
                    .iter()
                    .find_map(|(child_name, child)| {
                        (child_name == identifier_text(name)).then_some(*child)
                    })?,
            };
        }

        Some(current)
    }

    fn module_is_descendant_of(&self, module: ModuleId, ancestor: ModuleId) -> bool {
        let mut current = Some(module);
        while let Some(module) = current {
            if module == ancestor {
                return true;
            }
            current = self.parent_module(module);
        }
        false
    }

    pub(crate) fn local_defs(&self) -> &[LocalDefData] {
        self.local_defs.as_slice()
    }

    /// Returns local definition data allocated so far during construction.
    pub fn local_def(&self, local_def: LocalDefId) -> Option<&LocalDefData> {
        self.local_defs.get(local_def)
    }

    /// Returns enum variant data allocated so far during construction.
    pub fn local_enum_variant(
        &self,
        local_enum_variant: LocalEnumVariantId,
    ) -> Option<&LocalEnumVariantData> {
        self.local_enum_variants.get(local_enum_variant)
    }

    pub fn local_enum_variant_entries_for_enum(
        &self,
        enum_def: LocalDefId,
    ) -> impl Iterator<Item = LocalEnumVariantEntry<'_>> {
        self.local_enum_variants
            .iter_with_ids()
            .filter(move |(_, variant)| variant.enum_def == enum_def)
            .map(move |(id, data)| LocalEnumVariantEntry::new(self.own_ref, id, data))
    }

    /// Returns a declarative macro payload allocated so far during construction.
    pub fn macro_definition(&self, local_def: LocalDefId) -> Option<&MacroDefinitionData> {
        self.macro_definitions.get(&local_def)
    }

    /// Returns imports allocated so far during construction.
    pub fn imports(&self) -> &[ImportData] {
        self.imports.as_slice()
    }

    /// Freeze each module and move declaration arenas into the retained map.
    pub fn build(self) -> DefMap {
        // Keep allocation order: parent links, imports, and bindings already contain these IDs.
        // Allocate all three records together so a ModuleId selects the same module in each arena.
        let mut modules = Arena::new();
        let mut scopes = Arena::new();
        let mut docs = Arena::new();
        for module in self.modules.into_vec() {
            let (data, scope, documentation) = module.freeze();
            modules.alloc(data);
            scopes.alloc(scope);
            docs.alloc(documentation);
        }
        DefMap {
            own_ref: self.own_ref,
            data: DefMapData {
                scopes,
                docs,
                modules,
                local_defs: self.local_defs,
                local_enum_variants: self.local_enum_variants,
                macro_definitions: self.macro_definitions,
                foreign_blocks: self.foreign_blocks,
                local_impls: self.local_impls,
                imports: self.imports,
            },
        }
    }
}

/// Frozen namespace map for one analyzed scope.
///
/// There can be several DefMaps per crate: one for its module declarations, plus maps for
/// body-local declarations. Blocks can introduce names and imports too, so those lexical scopes
/// are represented as synthetic modules.
///
/// Target publication splits the completed map into [`StoredDefMap`] outputs. Body-local readers
/// keep the smaller owned map with the body's other declarations.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, Shrink)]
pub struct DefMap {
    /// Ref to this defmap, which can be used to emit correct refs.
    own_ref: DefMapRef,
    /// Actual defmap layout for the corresponding scope.
    data: DefMapData,
}

impl DefMap {
    pub fn view(&self) -> DefMapView<'_> {
        DefMapView::local(self)
    }

    pub fn module_scope(&self, id: ModuleId) -> Option<&ItemScope> {
        self.data.scopes.get(id)
    }

    pub fn module_docs(&self, id: ModuleId) -> Option<&ModuleDocumentation> {
        self.data.docs.get(id).and_then(Option::as_ref)
    }

    pub fn own_ref(&self) -> DefMapRef {
        self.own_ref
    }

    /// Returns all modules in stable module-id order.
    pub fn modules(&self) -> &[ModuleData] {
        self.data.modules.as_slice()
    }

    /// Returns module data by id.
    pub fn module(&self, module_id: ModuleId) -> Option<&ModuleData> {
        self.data.modules.get(module_id)
    }

    /// Returns local definition data by id.
    pub fn local_def(&self, local_def: LocalDefId) -> Option<&LocalDefData> {
        self.data.local_defs.get(local_def)
    }

    /// Returns all local definitions in stable local-def-id order.
    pub fn local_defs(&self) -> &[LocalDefData] {
        self.data.local_defs.as_slice()
    }

    pub fn local_def_refs(&self) -> impl Iterator<Item = LocalDefRef> {
        (0..self.data.local_defs.len()).map(|id| LocalDefRef {
            origin: self.own_ref,
            local_def: LocalDefId(id),
        })
    }

    /// Returns enum variant data by id.
    pub fn local_enum_variant(
        &self,
        local_enum_variant: LocalEnumVariantId,
    ) -> Option<&LocalEnumVariantData> {
        self.data.local_enum_variants.get(local_enum_variant)
    }

    pub fn local_enum_variant_entries_for_enum(
        &self,
        enum_def: LocalDefId,
    ) -> impl Iterator<Item = LocalEnumVariantEntry<'_>> {
        let origin = self.own_ref;
        self.data
            .local_enum_variants
            .iter_with_ids()
            .filter(move |(_, variant)| variant.enum_def == enum_def)
            .map(move |(id, data)| LocalEnumVariantEntry::new(origin, id, data))
    }

    /// Returns a declarative macro payload by its local definition id.
    pub fn macro_definition(&self, local_def: LocalDefId) -> Option<&MacroDefinitionData> {
        self.data.macro_definitions.get(&local_def)
    }

    /// Returns the retained extern-block owner for a foreign declaration.
    pub fn foreign_block(&self, local_def: LocalDefId) -> Option<ItemSource> {
        self.data.foreign_blocks.get(&local_def).copied()
    }

    /// Returns impl block data by id.
    pub fn local_impl(&self, local_impl: LocalImplId) -> Option<&LocalImplData> {
        self.data.local_impls.get(local_impl)
    }

    /// Returns all impl blocks in stable local-impl-id order.
    pub fn local_impls(&self) -> &[LocalImplData] {
        self.data.local_impls.as_slice()
    }

    pub fn local_impl_refs(&self) -> impl Iterator<Item = LocalImplRef> {
        (0..self.data.local_impls.len()).map(|id| LocalImplRef {
            origin: self.own_ref,
            local_impl: LocalImplId(id),
        })
    }

    /// Returns all imports in stable import-id order.
    pub fn imports(&self) -> &[ImportData] {
        self.data.imports.as_slice()
    }

    pub fn import(&self, import: ImportId) -> Option<&ImportData> {
        self.data.imports.get(import)
    }
}

impl MemorySize for DefMap {
    fn record_memory_children(&self, recorder: &mut MemoryRecorder) {
        recorder.scope("data", |recorder| {
            MemorySize::record_memory_children(&self.data, recorder);
        });
    }
}
