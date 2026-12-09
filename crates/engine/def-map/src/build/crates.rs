//! Mutable crate ownership during DefMap construction.
//!
//! Collection, import resolution, and macro expansion work on the active builder. File loading can
//! grow its source context without replacing its module scopes. Finishing consumes the builder,
//! keeping frozen crate data and generated declarations while dropping the build-only queues.

use std::{
    collections::{BTreeMap, HashMap},
    mem,
    sync::Arc,
};

use anyhow::Context as _;
use rg_cfg_eval::{CfgEvaluator, CfgOptions};
use rg_ir_model::{CrateRef, DefId, FileId, ModuleId, ModuleRef};
use rg_item_tree::{ItemNode, ItemTreeRef, ItemTrees};
use rg_macro_runtime::ExpansionOrigin;
use rg_parse::ModuleFileContext;
use rg_std::NativeOsString;
use rg_text::{Name, RustEdition};
use rg_tt::Span as TtSpan;
use rg_workspace::TargetKind;

use super::{
    macros::{
        AssociatedItemInput, AssociatedItemOwner, BangMacroCall, BangMacroCallState,
        ItemMacroExpansion, ItemMacroInvocation, MacroCallOrigin, MacroCallSite, MacroScopeData,
        PendingGeneratedModule, PendingInclude, PendingMacroExpansionLimitReport,
    },
    output::CrateBuildOutput,
};
use crate::{
    CrateData, DefMapBuilder, GeneratedItemStore, ItemScopeBuilder, ItemSource, ItemSourceKind,
    MacroExpansionLimitReport, MacroSourceFileRequest, NameBinding, Namespace,
};

/// Collects one crate's declarations and build-only macro work before freezing.
///
/// The DefMap builder owns each module's structure, direct declarations, and resolved imports.
/// Crate-wide context and pending macro work stay here.
pub(crate) struct CrateBuilder {
    pub(super) expander_work: HashMap<usize, usize>,
    pub(super) pending_expander_items: Vec<super::macros::ExpanderItem>,
    pub(super) expanders_in_dependencies: bool,
    pub(crate) crate_ref: CrateRef,
    pub(crate) crate_name: String,
    pub(crate) root_module: ModuleId,
    pub(crate) edition: RustEdition,
    /// Cargo-target-specific cfg values used to decide which collected items really exist.
    pub(crate) cfg_options: CfgOptions,
    pub(crate) target_kind: TargetKind,
    /// Package-local files available to context-sensitive module traversal.
    ///
    /// Construction refreshes this map after the source loader adds late
    /// source files. Frozen DefMaps retain only the selected `definition_file` ids.
    pub(crate) known_module_files: Arc<KnownModuleFiles>,
    pub(crate) def_map_builder: DefMapBuilder,
    pub(crate) generated_items: GeneratedItemStore,
    pub(crate) extern_prelude: ExternPreludeBuilder,
    pub(crate) prelude: Option<ModuleRef>,
    pub(crate) member_inputs: HashMap<AssociatedItemOwner, AssociatedItemInput>,
    pub(crate) macro_scopes: MacroScopeData,
    pub(crate) macro_expansions: Vec<ItemMacroExpansion>,
    /// Requests from the latest expansion batch, cleared after source loading.
    pub(crate) macro_source_file_requests: Vec<MacroSourceFileRequest>,
    /// Generated module declarations waiting for the project boundary to capture their files.
    ///
    /// The surrounding macro has already been expanded and collected. Keeping this small
    /// pending operation lets collection finish without replaying that expansion or duplicating the
    /// other items it produced.
    pub(crate) pending_generated_modules: Vec<PendingGeneratedModule>,
    /// Builtin includes waiting for the project boundary to capture their source files.
    pub(crate) pending_includes: Vec<PendingInclude>,
    pub(crate) macro_expansion_limit: Option<PendingMacroExpansionLimitReport>,
}

impl CrateBuilder {
    /// A derive can come from a source file or from another macro's output. Keep the original
    /// item-tree source alongside the item so the generated impl retains its source provenance.
    pub(crate) fn source_item<'a>(
        &'a self,
        package: &'a ItemTrees,
        source: ItemSource,
    ) -> anyhow::Result<Option<(&'a ItemNode, ItemTreeRef)>> {
        let (item, origin_source) = match source.kind {
            ItemSourceKind::ItemTree(source) => (package.item(source), source),
            ItemSourceKind::Generated(source) => {
                let source_data = self
                    .generated_items
                    .source(source.source())
                    .context("fetch generated macro owner")?;
                (self.generated_items.item(source), source_data.origin_source)
            }
            ItemSourceKind::Synthetic(_) | ItemSourceKind::Body(_) => return Ok(None),
        };
        Ok(item.map(|item| (item, origin_source)))
    }

    /// Move settled data into the result and discard build-only work queues.
    /// Generated declarations remain separate because Semantic IR still needs their item syntax.
    /// Deferred owners retain the textual scope needed to resolve their unexpanded member calls.
    pub(crate) fn finish(mut self, package_name: &str) -> CrateBuildOutput {
        for expansion in &self.macro_expansions {
            let site = match &expansion.invocation {
                ItemMacroInvocation::Bang(call) => {
                    if call.has_copy_coverage || call.site.forwarding.is_some() {
                        continue;
                    }
                    call.site.call_site
                }
                ItemMacroInvocation::AttributeOrDerive { site, .. } => *site,
            };
            self.generated_items.record_unverified_call(site);
        }
        let macro_expansion_limit =
            self.macro_expansion_limit
                .map(|report| MacroExpansionLimitReport {
                    package_name: package_name.to_owned(),
                    crate_name: self.crate_name.clone(),
                    groups: report.groups,
                    omitted_call_count: report.omitted_call_count,
                });
        // Const arithmetic uses the analyzed target's pointer width.
        let target_pointer_width = self
            .cfg_options
            .key_values()
            .iter()
            .find(|value| value.key() == "target_pointer_width")
            .and_then(|value| value.value().parse().ok());
        let data = CrateData::new(
            self.target_kind,
            target_pointer_width,
            self.crate_name,
            self.root_module,
            self.extern_prelude.freeze(),
            self.prelude,
            self.def_map_builder.build(),
        );
        CrateBuildOutput {
            data,
            generated_items: self.generated_items,
            macro_scopes: self.macro_scopes,
            member_inputs: self.member_inputs,
            macro_expansion_limit,
        }
    }

    /// Keep the proc-macro implementation private before exposing the completed crate.
    pub(crate) fn censor_proc_macro_exports(&mut self) {
        if self.target_kind != TargetKind::ProcMacro {
            return;
        }
        let root = self.root_module;
        let mut scope = mem::take(
            self.def_map_builder
                .module_scope_mut(root)
                .expect("proc-macro root scope exists"),
        );
        self.censor_proc_macro_scope(root, &mut scope);
        *self
            .def_map_builder
            .module_scope_mut(root)
            .expect("proc-macro root scope exists") = scope;
    }

    /// Charge all descendants of the same written call together. The fixed charge bounds
    /// the number of tiny expansions; the byte charge bounds large copies.
    pub(crate) fn reserve_expander_work(&mut self, mut call: usize, cost: usize) -> bool {
        while let MacroCallOrigin::Generated { parent_call } = self.macro_expansions[call].origin {
            call = parent_call;
        }
        let spent = self.expander_work.entry(call).or_default();
        *spent = spent.saturating_add(cost);
        *spent <= 1024 * 1024
    }

    pub(crate) fn push_macro_call(&mut self, call: MacroCallSite, origin: MacroCallOrigin) {
        let expansion_origin = origin.expansion_origin(&self.macro_expansions);
        let state = if self.reserve_generated_call(origin) {
            BangMacroCallState::Pending
        } else {
            BangMacroCallState::RecursionLimitReached
        };
        self.macro_expansions.push(ItemMacroExpansion {
            invocation: ItemMacroInvocation::Bang(BangMacroCall {
                site: call,
                state,
                has_copy_coverage: false,
            }),
            origin,
            expansion_origin,
        });
    }

    /// An attribute or derive already has its output. Record its place in the ancestry so
    /// calls emitted by that output inherit the same limits and source-editing rules.
    pub(crate) fn record_expander_output(
        &mut self,
        name: String,
        site: TtSpan,
        origin: MacroCallOrigin,
    ) -> Option<usize> {
        let limit_reached = !self.reserve_generated_call(origin)
            || origin.reaches_recursion_limit(&self.macro_expansions);
        let id = self.macro_expansions.len();
        self.macro_expansions.push(ItemMacroExpansion {
            invocation: ItemMacroInvocation::AttributeOrDerive {
                name,
                site,
                limit_reached,
            },
            origin,
            expansion_origin: ExpansionOrigin::ProcExpander,
        });
        (!limit_reached).then_some(id)
    }

    fn reserve_generated_call(&mut self, origin: MacroCallOrigin) -> bool {
        const GENERATED_CALL_COST: usize = 4096;
        match origin {
            MacroCallOrigin::Generated { parent_call }
                if self.macro_expansions[parent_call]
                    .expansion_origin
                    .is_from_proc_expander() =>
            {
                self.reserve_expander_work(parent_call, GENERATED_CALL_COST)
            }
            _ => true,
        }
    }

    pub(crate) fn cfg_evaluator(&self) -> CfgEvaluator<'_> {
        CfgEvaluator::new(&self.cfg_options, self.target_kind.enables_test_cfg())
    }

    pub(crate) fn resolve_module_file(
        &self,
        context: &ModuleFileContext,
        module_name: &str,
        path_override: Option<&str>,
    ) -> Option<(FileId, Arc<ModuleFileContext>)> {
        self.known_module_files
            .resolve(context, module_name, path_override)
    }

    /// Make a collected scope obey the external export rules of a proc-macro crate.
    ///
    /// A function marked `#[proc_macro]` is a normal value inside its own source crate, but another
    /// crate may see only its macro identity. Apply the same export boundary to initial
    /// declarations and to imported bindings before other crates read them.
    pub(crate) fn censor_proc_macro_scope(&self, module: ModuleId, scope: &mut ItemScopeBuilder) {
        if self.target_kind != TargetKind::ProcMacro || module != self.root_module {
            return;
        }

        let root = ModuleRef::krate(self.crate_ref, self.root_module);
        scope.censor_public_bindings(root, |namespace, binding| {
            self.allow_public_binding(module, namespace, binding)
        });
    }

    /// Check what may stay public at a proc-macro crate root.
    /// Initial scope censoring and later import insertions share this rule, so an imported name
    /// cannot bypass the export boundary after other crates have started reading the scope.
    pub(crate) fn allow_public_binding(
        &self,
        module: ModuleId,
        namespace: Namespace,
        binding: &NameBinding,
    ) -> bool {
        if self.target_kind != TargetKind::ProcMacro || module != self.root_module {
            return true;
        }
        let root = ModuleRef::krate(self.crate_ref, self.root_module);
        if namespace != Namespace::Macros || !binding.has_direct_declaration() {
            return false;
        }
        let DefId::Local(local) = binding.def else {
            return false;
        };
        local.origin == root.origin
            && self
                .def_map_builder
                .macro_definition(local.local_def)
                .and_then(|data| data.proc_macro_implementation())
                .is_some()
    }
}

/// Mutable crate-wide extern prelude assembled while DefMap is built.
///
/// Cargo dependency names provide the initial roots. A root declaration such as
/// `extern crate alloc as alloc_crate;` then adds `alloc_crate` for every real module in the
/// crate. Rust gives only crate-root `extern crate` declarations this behavior; ordinary root
/// items and declarations inside nested modules do not become unqualified child-module names.
///
/// Explicit aliases stay separate while collection is mutable. The source name in a later
/// `extern crate` declaration must still name a Cargo dependency, not an alias introduced by an
/// earlier declaration.
pub(crate) struct ExternPreludeBuilder {
    implicit_roots: HashMap<Name, ModuleRef>,
    explicit_aliases: HashMap<Name, ModuleRef>,
}

impl ExternPreludeBuilder {
    pub(crate) fn new(implicit_roots: HashMap<Name, ModuleRef>) -> Self {
        Self {
            implicit_roots,
            explicit_aliases: HashMap::new(),
        }
    }

    /// Resolve the source spelling of an `extern crate` declaration.
    pub(crate) fn extern_crate_source(&self, name: &Name) -> Option<ModuleRef> {
        self.implicit_roots.get(name).copied()
    }

    /// Resolve a first path segment through explicit aliases, then Cargo-provided roots.
    pub(crate) fn resolve(&self, name: &str) -> Option<ModuleRef> {
        self.explicit_aliases
            .get(name)
            .or_else(|| self.implicit_roots.get(name))
            .copied()
    }

    pub(crate) fn insert_explicit_alias(&mut self, name: Name, module: ModuleRef) {
        self.explicit_aliases.insert(name, module);
    }

    /// Freeze the two construction sources into the query-facing extern prelude.
    pub(crate) fn freeze(mut self) -> HashMap<Name, ModuleRef> {
        self.implicit_roots.extend(self.explicit_aliases);
        self.implicit_roots
    }
}

/// Module spellings reached by source discovery, mapped to canonical files.
#[derive(Clone)]
pub(crate) struct KnownModuleFiles(pub(super) BTreeMap<NativeOsString, FileId>);

impl KnownModuleFiles {
    fn resolve(
        &self,
        context: &ModuleFileContext,
        module_name: &str,
        path_override: Option<&str>,
    ) -> Option<(FileId, Arc<ModuleFileContext>)> {
        context
            .resolve_known_module_name(module_name, path_override, |path| {
                self.0
                    .get(&NativeOsString::from_os_str(path.as_os_str()))
                    .copied()
            })
            .map(|(file_id, context)| (file_id, Arc::new(context)))
    }
}
