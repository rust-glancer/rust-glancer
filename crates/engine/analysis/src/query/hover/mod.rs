//! Builds hover payloads from resolved analysis declarations.

mod formatting;

use anyhow::Context as _;
use rg_ir_model::{CrateRef, FileId, SemanticItemRef, SourceLocation, identity::DeclarationRef};
use rg_ir_view::{
    display::ty_label::TypeRenderer,
    item::{
        details::{DeclarationDetails, DeclarationDetailsContext, DeclarationDetailsView},
        initializer::InitializerView,
    },
    ty::{IndexedType, TyView},
};
use rg_std::UniqueVec;

use crate::{
    Analysis, SymbolKind,
    documentation::{DocumentationLinkResolver, SourceDocumentationQuery},
    model::{HoverBlock, HoverInfo, SymbolAt},
    query::navigation::NavigationTargetProjection,
    source_symbol::{SourceSymbol, SourceSymbolResolver},
};

pub(crate) struct HoverResolver<'a, 'db>(&'a Analysis<'db>);

impl<'a, 'db> HoverResolver<'a, 'db> {
    pub(crate) fn new(analysis: &'a Analysis<'db>) -> Self {
        Self(analysis)
    }

    pub(crate) fn hover(
        &self,
        crate_ref: CrateRef,
        file_id: FileId,
        offset: u32,
        include_type_targets: bool,
    ) -> anyhow::Result<Option<HoverInfo>> {
        let symbols = if let Some(link) = SourceDocumentationQuery::new(self.0)
            .link_at(crate_ref, file_id, offset)
            .context("find hovered documentation link")?
        {
            vec![SourceSymbol::plain_declaration(
                link.declaration,
                crate_ref,
                file_id,
                SourceLocation::direct(link.span),
            )]
        } else {
            self.0
                .source_symbols_at_for_query(crate_ref, file_id, offset)?
        };
        // A repeated argument may have different meanings at its expanded uses. Show each result,
        // while folding identical hover blocks back into one entry for the written token.
        let mut range = None;
        let mut blocks = UniqueVec::new();
        let mut types = include_type_targets.then(UniqueVec::new);
        for source in symbols {
            let span = source.span();
            let rendered = self.hover_blocks(crate_ref, source.into_symbol(), types.as_mut())?;
            if !rendered.is_empty() {
                range.get_or_insert(span);
                blocks.extend(rendered);
            }
        }
        if blocks.is_empty() {
            return Ok(None);
        }

        let mut type_targets = Vec::new();
        if let Some(types) = types {
            let projection = NavigationTargetProjection::new(self.0.view_db());
            for declaration in types {
                rg_std::check_cancel!(self.0, "hover type targets");
                if let Some(target) = projection.hover_type_target(declaration)? {
                    type_targets.push(target);
                }
            }
            type_targets.sort_by(|left, right| left.path.cmp(&right.path));
        }
        Ok(Some(HoverInfo {
            range,
            blocks: blocks.into_vec(),
            type_targets,
        }))
    }

    fn hover_blocks(
        &self,
        crate_ref: CrateRef,
        symbol: SymbolAt,
        mut type_declarations: Option<&mut UniqueVec<DeclarationRef>>,
    ) -> anyhow::Result<Vec<HoverBlock>> {
        let source_symbols = SourceSymbolResolver::new(self.0.view_db());
        let declarations = source_symbols.declarations_for_symbol(symbol.clone())?;
        let context = DeclarationDetailsContext::new(Self::module_display_name_for_symbol(&symbol));
        let edition = self.0.view_db().crate_edition(crate_ref)?;
        let details = DeclarationDetailsView::new(self.0.view_db(), edition);
        let type_renderer = TypeRenderer::new(self.0.view_db(), edition);
        let mut blocks = Vec::new();

        for declaration in declarations {
            let Some(details) = details.details_for_declaration(declaration, &context)? else {
                continue;
            };
            let mut block = self
                .hover_block(declaration, details)
                .context("resolve hover documentation")?;
            if let Some(types) = &mut type_declarations
                && let DeclarationRef::Item(
                    item @ (SemanticItemRef::Function(_) | SemanticItemRef::Trait(_)),
                ) = declaration
            {
                types.extend(TyView::new(self.0.view_db()).signature_type_declarations(item)?);
            }
            if let (SymbolAt::Expr { expr }, DeclarationRef::Field(field)) = (&symbol, declaration)
            {
                // On `packet.value`, keep the declaration `value: T` and show what `T` became
                // for this receiver. Compare labels too, since distinct types can render alike.
                let types = TyView::new(self.0.view_db());
                if let Some(inferred) = types.ty_for_field_access(*expr, field)?
                    && let Some(declared) = types.ty_for_declaration(declaration)?
                    && inferred != declared
                    && let Some(label) = type_renderer.render(&inferred)?
                    && type_renderer.render(&declared)?.as_deref() != Some(label.as_str())
                {
                    block.ty = Some(label);
                }
            }
            blocks.push(block);
        }

        // Reuse the selected occurrence and the same type traversal as goto-type-definition.
        // A plain declaration hover can still skip inference entirely.
        if (blocks.is_empty() || type_declarations.is_some())
            && let Some(ty) = source_symbols.ty_for_symbol(symbol)?
        {
            if blocks.is_empty()
                && let Some(block) = self.hover_for_ty(&type_renderer, &ty)?
            {
                blocks.push(block);
            }
            if let Some(types) = type_declarations
                && !blocks.is_empty()
            {
                types.extend(ty.contained_type_declarations());
            }
        }

        Ok(blocks)
    }

    fn module_display_name_for_symbol(symbol: &SymbolAt) -> Option<String> {
        match symbol {
            SymbolAt::TypePath { type_path, .. } => type_path.path().last_segment_label(),
            SymbolAt::ValuePath { path, .. } | SymbolAt::UsePath { path, .. } => {
                path.last_segment_label()
            }
            SymbolAt::FunctionBody { .. }
            | SymbolAt::Declaration { .. }
            | SymbolAt::Expr { .. }
            | SymbolAt::RecordField { .. } => None,
        }
    }

    fn hover_for_ty(
        &self,
        renderer: &TypeRenderer<'_, '_>,
        ty: &IndexedType,
    ) -> anyhow::Result<Option<HoverBlock>> {
        let Some(signature) = renderer.render(ty)? else {
            return Ok(None);
        };
        Ok(Some(HoverBlock {
            kind: SymbolKind::TypeAlias,
            path: None,
            signature: None,
            ty: Some(signature),
            docs: None,
            doc_links: Vec::new(),
        }))
    }

    fn hover_block(
        &self,
        declaration: DeclarationRef,
        details: DeclarationDetails,
    ) -> anyhow::Result<HoverBlock> {
        let (kind, path, signature, docs) = details.into_parts();
        // Item previews can contain elided fields (`...`), so retain their existing layout.
        // Function headers have no preview limit and benefit from Rust-aware line wrapping.
        let mut signature = signature.map(|signature| match kind {
            SymbolKind::Function | SymbolKind::Method => {
                formatting::function_signature(&signature).unwrap_or(signature)
            }
            _ => signature,
        });
        // Initializer details belong to hover. Shared declaration signatures used for completion
        // and generated code omit both evaluated values and source previews.
        let initializer = match declaration {
            DeclarationRef::Item(SemanticItemRef::Const(item)) => Some(item.into()),
            DeclarationRef::Item(SemanticItemRef::Static(item)) => Some(item.into()),
            _ => None,
        };
        if let Some(initializer) = initializer
            && let Some(signature) = &mut signature
            && let Some(value) = InitializerView::new(self.0.view_db()).render(initializer)?
        {
            signature.push_str(" = ");
            signature.push_str(&value);
        }
        let doc_links = match &docs {
            Some(docs) => DocumentationLinkResolver::new(self.0.view_db())
                .resolve(declaration, docs)
                .context("resolve hover item links")?,
            None => Vec::new(),
        };
        Ok(HoverBlock {
            kind,
            path,
            signature,
            ty: None,
            docs,
            doc_links,
        })
    }
}
