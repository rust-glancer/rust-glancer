//! Find the declaration behind a written attribute such as `#[macros::trace(skip(request))]`.
//!
//! The cursor selects the `trace` token, and the full path resolves in the item's enclosing scope.
//! The macro declaration provides Rustdoc and a source location even without an expander rule.

use rg_body_ir::ExprKind;
use rg_cfg_eval::CfgEvaluator;
use rg_def_map::{DefMapQuery, MacroDefinitionKind, ModuleOrigin};
use rg_ir_model::{
    CrateRef, DefMapRef, FileId, GenericDefRef, ModuleId, ModuleRef, Path, Span,
    identity::DeclarationRef,
};
use rg_item_tree::ItemLowering;
use rg_parse::enclosing_inline_module_path;
use rg_semantic_ir::{ItemStoreQuery, SemanticItemSource as _, SourceSelection};
use rg_std::ExpectedUnique;
use rg_syntax::{
    AstNode as _, SyntaxNode, algo::find_node_at_offset, ast, utils::normalized_syntax_text,
};

use crate::IndexedViewDb;

pub(crate) struct AttributeSourceScanner<'a, 'db> {
    db: &'a IndexedViewDb<'db>,
    krate: CrateRef,
    file: FileId,
    offset: u32,
}

impl<'a, 'db> AttributeSourceScanner<'a, 'db> {
    pub(crate) fn new(
        db: &'a IndexedViewDb<'db>,
        krate: CrateRef,
        file: FileId,
        offset: u32,
    ) -> Self {
        Self {
            db,
            krate,
            file,
            offset,
        }
    }

    pub(crate) fn scan(&self) -> anyhow::Result<Option<(DeclarationRef, Span)>> {
        let root = self.db.source_syntax(self.krate, self.file)?.syntax_node();
        if self.offset > u32::from(root.text_range().end()) {
            return Ok(None);
        }
        let Some(attr) = find_node_at_offset::<ast::Attr>(&root, self.offset.into()) else {
            return Ok(None);
        };
        let Some(owner) = attr.syntax().parent().and_then(ast::Item::cast) else {
            return Ok(None);
        };
        let Some(meta) = attr.meta().filter(|_| attr.kind().is_outer()) else {
            return Ok(None);
        };

        let config = self.db.crate_config(self.krate)?;
        let cfg = config.cfg();
        // A `cfg_attr` can supply the macro name. Look at the attributes that apply to this target
        // and select only the final name in the path, leaving argument tokens to their own lookup.
        let mut active_metas = Vec::new();
        CfgEvaluator::collect_active_metas(Some(cfg), meta, &mut active_metas);
        let Some((path, span)) = active_metas.into_iter().find_map(|meta| {
            if !ItemLowering::may_be_macro_attribute(meta.clone()) {
                return None;
            }
            let path = meta.path()?;
            let name = path.segment()?.name_ref()?;
            let span = Span::from_text_range(name.syntax().text_range());
            span.touches(self.offset).then_some((path, span))
        }) else {
            return Ok(None);
        };
        if owner
            .syntax()
            .ancestors()
            .filter_map(ast::AnyHasAttrs::cast)
            .any(|attrs| !cfg.is_syntax_enabled(&attrs))
        {
            return Ok(None);
        }
        let Some(path) = Path::from_text(&normalized_syntax_text(&path), None) else {
            return Ok(None);
        };

        // For `#[decorate] mod nested { ... }`, look up `decorate` in the enclosing module.
        let Some(parent) = owner.syntax().parent() else {
            return Ok(None);
        };
        let definitions = DefMapQuery::new(self.db);
        let resolver = definitions.name_resolver();
        let module = if let Some(block) = parent.ancestors().find_map(ast::BlockExpr::cast) {
            let inline_module = parent
                .ancestors()
                .take_while(|node| node != block.syntax())
                .find_map(ast::Module::cast);
            let Some((module, fallback)) = self.block_scope(&block, inline_module)? else {
                return Ok(None);
            };
            resolver.attribute_scope(module, fallback, &path)?
        } else {
            let inline_path = enclosing_inline_module_path(&parent);
            match self
                .db
                .def_map
                .module_for_inline_path(self.krate, self.file, &inline_path)?
            {
                Some(module) => module,
                None => {
                    let Some(module) = self.indexed_item_scope(&owner)? else {
                        return Ok(None);
                    };
                    module
                }
            }
        };
        let Some(definition) = resolver.attribute_definition(module, &path)? else {
            return Ok(None);
        };
        Ok((definition.data.kind == MacroDefinitionKind::Attribute)
            .then(|| (DeclarationRef::local_def(definition.def_ref), span)))
    }

    /// `include!("items.rs")` inserts items into the module that called it. A `#[decorate]` in the
    /// included file can use an import from that module. Match the written item to its indexed
    /// declaration and use the owner when it identifies a single module.
    fn indexed_item_scope(&self, owner: &ast::Item) -> anyhow::Result<Option<ModuleRef>> {
        let origin = DefMapRef::Crate(self.krate);
        let Some(definitions) = self.db.definitions_for_origin(origin)? else {
            return Ok(None);
        };
        let span = Span::from_text_range(owner.syntax().text_range());
        let items = ItemStoreQuery::new(self.db);
        let mut modules = ExpectedUnique::new();
        for item in self
            .db
            .source_items(origin, SourceSelection::at(self.file, self.offset))?
        {
            if item.source().file_id == self.file
                && self.db.item_span(item, definitions)? == Some(span)
                && let Some(context) =
                    items.type_path_context_for_generic_def(GenericDefRef::from(item.item()))?
            {
                modules.push(context.module);
            }
        }
        Ok(modules.into_option())
    }

    /// Match the written block to its lowered scope so block imports can shadow module imports.
    /// The body's fallback module supplies the scope when name lookup leaves the block.
    fn block_scope(
        &self,
        block: &ast::BlockExpr,
        inline_module: Option<ast::Module>,
    ) -> anyhow::Result<Option<(ModuleRef, ModuleRef)>> {
        let span = Span::from_text_range(block.syntax().text_range());
        for (body_ref, body) in self
            .db
            .body_ir
            .bodies(self.krate, SourceSelection::at(self.file, self.offset))?
        {
            for expr in body.exprs() {
                if let ExprKind::Block { .. } = expr.kind {
                    let source = body.source_at(expr.source);
                    if source.is_written_in_file(self.file) && source.span == span {
                        let origin = DefMapRef::Body(body_ref);
                        if let Some(inline) = inline_module {
                            // A named module inside a block uses its own scope for both lookups.
                            return Ok(self
                                .inline_module_scope(origin, inline.syntax())?
                                .map(|module| (module, module)));
                        }
                        let module = ModuleRef {
                            origin,
                            module: ModuleId(expr.scope.0),
                        };
                        return Ok(Some((module, body.fallback_module())));
                    }
                }
            }
        }
        Ok(None)
    }

    fn inline_module_scope(
        &self,
        origin: DefMapRef,
        syntax: &SyntaxNode,
    ) -> anyhow::Result<Option<ModuleRef>> {
        let Some(def_map) = self.db.definitions_for_origin(origin)? else {
            return Ok(None);
        };
        let span = Span::from_text_range(syntax.text_range());
        for (index, module) in def_map.modules()?.iter().enumerate() {
            if let ModuleOrigin::Inline {
                declaration_source,
                declaration_location,
            } = module.origin
                && declaration_source.file_id == self.file
                && self
                    .db
                    .source_span(origin, declaration_source, declaration_location)?
                    == span
            {
                return Ok(Some(ModuleRef {
                    origin,
                    module: ModuleId(index),
                }));
            }
        }
        Ok(None)
    }
}
