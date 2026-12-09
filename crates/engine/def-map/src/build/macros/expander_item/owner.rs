use std::collections::HashSet;

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{BodySource, CrateRef, FileId, PackageSlot, Span};
use rg_macro_runtime::{ExpansionParseKind, ExpansionSyntax};
use rg_source::QueryContext;
use rg_syntax::{
    AstNode as _, TextRange,
    ast::{self, HasAttrs as _},
};
use rg_text::RustEdition;
use rg_tt::{
    Span as TtSpan, TokenOrigins, TokenOwner, TopSubtree,
    span::ExpanderInputSource,
    syntax_bridge::{
        ExpansionSpanMap, syntax_node_to_token_tree_with_span, syntax_range_to_token_tree,
    },
    tt::{DelimSpan, Delimiter, DelimiterKind, Leaf, Punct, Spacing, TopSubtreeBuilder},
};

use crate::{ItemSource, ItemSourceKind, source::GeneratedItemExpansion};

/// Byte positions are acquired only for an owner whose attributes might need expansion.
/// Written owners read the current query snapshot. Generated owners reopen the same
/// expansion tokens and their original source map.
enum OwnerOrigin {
    Written(ExpanderInputSource),
    Generated {
        spans: ExpansionSpanMap,
        fallback: TtSpan,
    },
}

pub(crate) struct OwnerSyntax {
    pub(super) item: ast::Item,
    origin: OwnerOrigin,
    pub(super) file: FileId,
}

impl OwnerSyntax {
    pub(super) fn written_function(
        function: ast::Fn,
        source: BodySource,
        krate: CrateRef,
        edition: RustEdition,
    ) -> Self {
        Self {
            item: ast::Item::Fn(function),
            file: source.file_id,
            origin: OwnerOrigin::Written(ExpanderInputSource::new(
                krate.package.0 as u32,
                source.file_id.as_raw(),
                source.span.start,
                rg_parse::syntax_edition(edition),
            )),
        }
    }

    pub(crate) fn open(
        source: ItemSource,
        location: rg_ir_model::SourceId,
        db: &QueryContext<'_>,
        krate: CrateRef,
        edition: rg_text::RustEdition,
        generated: Option<&GeneratedItemExpansion>,
    ) -> Result<Option<Self>> {
        let file = source.file_id;
        let (root, range, origin) = match source.kind {
            ItemSourceKind::ItemTree(_) => {
                let positions = rg_item_tree::file_declaration_sources(db, krate.package, file)?;
                let Some(range) = positions.get(location).copied() else {
                    return Ok(None);
                };
                let parse = rg_parse::source_syntax(db, file, edition)?;
                let factory = ExpanderInputSource::new(
                    krate.package.0 as u32,
                    file.as_raw(),
                    location.owner,
                    rg_parse::syntax_edition(edition),
                );
                (parse.syntax_node(), range, OwnerOrigin::Written(factory))
            }
            ItemSourceKind::Generated(item) => {
                let Some(expansion) = generated else {
                    return Ok(None);
                };
                let Some((_, range)) = expansion
                    .expander_items
                    .iter()
                    .find(|(id, _)| *id == item.item())
                else {
                    return Ok(None);
                };
                let (parse, spans) = ExpansionSyntax::parse_token_tree(
                    &expansion.syntax.tokens,
                    ExpansionParseKind::Items,
                );
                let spans = expansion
                    .forwarding
                    .as_ref()
                    .map(|f| f.restore_spans(&spans))
                    .unwrap_or(spans);
                (
                    parse.syntax_node(),
                    *range,
                    OwnerOrigin::Generated {
                        spans,
                        fallback: expansion.syntax.call_site,
                    },
                )
            }
            _ => return Ok(None),
        };
        let range = TextRange::new(range.start.into(), range.end.into());
        if !root.text_range().contains_range(range) {
            return Ok(None);
        }
        let element = root.covering_element(range);
        let item = element
            .ancestors()
            .find_map(ast::Item::cast)
            .filter(|i| i.syntax().text_range() == range);
        Ok(item.map(|item| Self { item, origin, file }))
    }

    pub(super) fn span(&self, range: TextRange) -> TtSpan {
        match &self.origin {
            OwnerOrigin::Written(source) => source.span(range),
            OwnerOrigin::Generated { spans, fallback } => {
                spans.span_for_range(range).unwrap_or_else(|| {
                    let mut synthetic = *fallback;
                    synthetic.origins = TokenOrigins::synthetic(synthetic.origins.first());
                    synthetic
                })
            }
        }
    }

    pub(super) fn physical_token(
        &self,
        token: TtSpan,
        db: &QueryContext<'_>,
    ) -> Result<Option<Span>> {
        let file = FileId::from_raw(token.anchor.file_id.raw_file_id());
        if file != self.file || token.origins.last().is_none() {
            return Ok(None);
        }
        Ok(match token.anchor.owner {
            TokenOwner::ExpanderInput(_) => token.expander_input_range().map(Span::from_text_range),
            TokenOwner::Declaration(_) => rg_item_tree::file_declaration_sources(
                db,
                PackageSlot(token.anchor.package as usize),
                file,
            )?
            .token_span(token),
            _ => None,
        })
    }

    /// A template can introduce the next macro's name. Its navigation still starts at
    /// the written invocation, while individual template tokens remain synthetic.
    pub(super) fn invocation_site(&self, range: TextRange) -> TtSpan {
        let span = self.span(range);
        match &self.origin {
            OwnerOrigin::Generated { fallback, .. } if span.origins.last().is_none() => *fallback,
            _ => span,
        }
    }

    /// The input to `#[observe]` is empty. For `#[observe(request)]` it contains
    /// the argument tokens with the same spans as the annotated item.
    pub(super) fn attribute_arguments(&self, meta: &ast::Meta, site: TtSpan) -> Option<TopSubtree> {
        match meta {
            ast::Meta::TokenTreeMeta(meta) => meta
                .token_tree()
                .map(|tree| syntax_node_to_token_tree_with_span(&tree, &mut |r| self.span(r))),
            ast::Meta::PathMeta(_) => Some(TopSubtree::empty(DelimSpan::from_single(site))),
            _ => None,
        }
    }

    /// Expand an active cfg_attr into its individual attributes. Consuming one nested
    /// macro preserves its siblings and all syntax after the declaration's attributes.
    pub(super) fn capture(
        &self,
        cfg: CfgEvaluator<'_>,
        removed: &HashSet<TextRange>,
    ) -> Option<TopSubtree> {
        let node = self.item.syntax();
        let range = node.text_range();
        if usize::from(range.len()) > rg_macro_runtime::expander_limits::MAX_BYTES {
            return None;
        }
        let site = self.span(range);
        let mut out = TopSubtreeBuilder::new(Delimiter::invisible_spanned(site));
        let mut start = range.start();
        let syntax = |range| syntax_range_to_token_tree(node, range, site, |r| self.span(r));
        for attr in self.item.attrs().filter(|a| a.kind().is_outer()) {
            let Some(meta) = attr.meta() else { continue };
            let conditional = matches!(meta, ast::Meta::CfgAttrMeta(_));
            if !conditional && !removed.contains(&meta.syntax().text_range()) {
                continue;
            }
            let attr_range = attr.syntax().text_range();
            out.extend_with_tt(
                syntax(TextRange::new(start, attr_range.start()))?
                    .view()
                    .token_trees(),
            );
            if conditional {
                let mut effective = Vec::new();
                CfgEvaluator::collect_active_metas(Some(cfg), meta, &mut effective);
                for nested in effective {
                    let range = nested.syntax().text_range();
                    if removed.contains(&range) {
                        continue;
                    }
                    let span = self.span(range);
                    out.push(Leaf::Punct(Punct {
                        char: '#',
                        spacing: Spacing::Alone,
                        span,
                    }));
                    out.open(DelimiterKind::Bracket, span);
                    out.extend_with_tt(syntax(range)?.view().token_trees());
                    out.close(span);
                }
            }
            start = attr_range.end();
        }
        out.extend_with_tt(
            syntax(TextRange::new(start, range.end()))?
                .view()
                .token_trees(),
        );
        Some(out.build())
    }
}
