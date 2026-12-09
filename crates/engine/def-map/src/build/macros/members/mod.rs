//! Retain and expand the declarations inside one saved trait or impl.
//!
//! Module collection records the owner without expanding its member macros. When a query needs
//! those members, this module reconstructs their declaration list using the saved call-site scope.
//!
//! Written members are read from the file declaration query. Generated owners retain only their
//! immediate declarations and cfg-select arm syntax; their parent expansion can then be discarded.
//! Members cannot introduce modules, so they need no module-directory context. An `include!`
//! resolves relative to the retained source file, just as it did at the owner's declaration.

use std::collections::HashMap;

use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, FileId, LocalDefId, LocalImplId, ModuleId, Span};
use rg_item_tree::{
    BuiltinMacroItem, CfgSelectArmPayload, ItemKind, ItemNode, ItemTreeId, ItemTreeRef,
    file_declarations,
};
use rg_macro_runtime::ExpansionOrigin;
use rg_source::QueryContext;
use rg_workspace::{PackageInput, TargetInput};
use wincode::{SchemaRead, SchemaWrite};

use super::ItemOrder;
use crate::{GeneratedSourceStore, ItemSource, ItemSourceKind};

mod expand;

/// Identity assigned when a trait or impl is collected, before semantic headers are lowered.
/// Two includes can reuse the same syntax while creating distinct owners in distinct scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AssociatedItemOwner {
    Trait(LocalDefId),
    Impl(LocalImplId),
}

/// One owner's declarations after replacing member macro calls with their output.
///
/// The list keeps source order, including generated members before the next written declaration.
/// Semantic lowering assigns member IDs from this list. After it copies the declaration meaning,
/// only source maps and file membership need to survive from this expansion result.
pub struct ExpandedAssociatedItems {
    pub items: Vec<(ItemSource, ItemNode)>,
    pub sources: GeneratedSourceStore,
    pub files: Vec<FileId>,
}

/// Enough source and scope information to read one owner's members after module collection ends.
///
/// For `impl Bag { methods!(); fn len(&self) { ... } }`, this keeps the call and `len` as source
/// declarations. It does not yet know which functions `methods!()` adds or their semantic IDs.
/// Written declarations can be read again from their file query; generated declarations need a
/// retained copy because the surrounding expansion's syntax is discarded.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub enum AssociatedItemInput {
    Source(AssociatedItemSource),
    /// Compiler-provided impls can supply only a header. This is an explicit empty member list,
    /// not a fallback for an owner whose capture was lost.
    Empty,
}

impl AssociatedItemInput {
    /// Read immediate declarations for lookup hints without expanding macros or signatures.
    pub fn declarations<'a>(
        &'a self,
        db: &'a QueryContext<'a>,
        krate: CrateRef,
    ) -> ajika::Result<Vec<(ItemSource, &'a ItemNode)>> {
        match self {
            Self::Source(source) => source.declarations(db, krate),
            Self::Empty => Ok(Vec::new()),
        }
    }

    /// Find the full written item that led to these members. For an impl produced by
    /// `#[macro] struct Foo { ... }`, this is the range of the annotated struct.
    pub fn written_origin_span(
        &self,
        db: &QueryContext<'_>,
        krate: CrateRef,
        file: FileId,
    ) -> ajika::Result<Option<Span>> {
        let Self::Source(source) = self else {
            return Ok(None);
        };
        let origin = source.origin_source;
        if origin.file_id != file {
            return Ok(None);
        }
        let declarations = file_declarations(db, krate.package, file)?;
        let items = declarations.items.value_ref(db)?;
        let Some(item) = items.items.get(origin.item) else {
            return Ok(None);
        };
        Ok(declarations
            .sources
            .value_ref(db)?
            .get(item.location)
            .copied())
    }

    /// Generated cfg_select arms can refer to sibling nodes in the same arena. Keep the
    /// referenced nodes with their owner; written members can be reopened from the file.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn capture(
        module: ModuleId,
        source: ItemSource,
        origin_source: ItemTreeRef,
        dollar_crate: Option<CrateRef>,
        expansion_origin: ExpansionOrigin,
        order: ItemOrder,
        items: &[ItemTreeId],
        item: impl Fn(ItemTreeId) -> ItemNode,
    ) -> Self {
        let generated = matches!(source.kind, ItemSourceKind::Generated(_)).then(|| {
            let mut nodes = HashMap::new();
            let mut pending = items.to_vec();
            while let Some(id) = pending.pop() {
                let node = item(id);
                // cfg_select arms refer to nodes in the same arena. Retain those nodes too,
                // without keeping unrelated declarations from the surrounding expansion.
                if let ItemKind::MacroCall(call) = &node.kind
                    && let Some(BuiltinMacroItem::CfgSelect { arms }) = &call.builtin
                {
                    for arm in arms {
                        if let CfgSelectArmPayload::Items(items) = &arm.payload {
                            pending.extend(items);
                        }
                    }
                }
                nodes.insert(id, node);
            }
            Box::new(GeneratedMembers {
                nodes,
                expansion_origin,
            })
        });
        Self::Source(AssociatedItemSource {
            module,
            source,
            origin_source,
            dollar_crate,
            order,
            items: items.to_vec(),
            generated,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct GeneratedMembers {
    expansion_origin: ExpansionOrigin,
    nodes: HashMap<ItemTreeId, ItemNode>,
}

/// Syntax and lexical context of a source-backed owner. Constructed together during collection,
/// so deferred expansion sees the module and textual macro scope of this particular owner.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct AssociatedItemSource {
    module: ModuleId,
    source: ItemSource,
    origin_source: ItemTreeRef,
    /// Definition crate for `$crate` in a generated owner. Lexical lookup still uses `module`.
    dollar_crate: Option<CrateRef>,
    order: ItemOrder,
    items: Vec<ItemTreeId>,
    generated: Option<Box<GeneratedMembers>>,
}

impl AssociatedItemSource {
    /// Read only the owner's immediate declarations. This also supplies cheap written-name hints
    /// without resolving any macro calls or constructing semantic signatures.
    fn declarations<'a>(
        &'a self,
        db: &'a QueryContext<'a>,
        krate: CrateRef,
    ) -> ajika::Result<Vec<(ItemSource, &'a ItemNode)>> {
        let config = PackageInput::at(krate.package).cfg(db)?;
        let kind = TargetInput::at(krate).kind(db)?;
        let cfg = CfgEvaluator::new(&config, kind.enables_test_cfg());
        let mut items = Vec::new();
        for &id in &self.items {
            let source = self.source.with_item(id);
            let node = self.item(db, krate, source)?;
            if cfg.is_enabled(&node.cfg) {
                items.push((source, node));
            }
        }
        Ok(items)
    }

    fn item<'a>(
        &'a self,
        db: &'a QueryContext<'a>,
        krate: CrateRef,
        source: ItemSource,
    ) -> ajika::Result<&'a ItemNode> {
        let node = match source.kind {
            ItemSourceKind::ItemTree(written) => {
                file_declarations(db, krate.package, written.file_id)?
                    .items
                    .value_ref(db)?
                    .items
                    .get(written.item)
            }
            ItemSourceKind::Generated(generated) => self
                .generated
                .as_ref()
                .and_then(|g| g.nodes.get(&generated.item())),
            _ => None,
        };
        node.ok_or_else(|| ajika::Error::application("associated declaration source is missing"))
    }
}
