//! The view of a Rust declaration available to structured rules. It exposes
//! properties such as a field's type and keeps the source locations of tokens
//! that a template copies from the declaration.

use std::cell::OnceCell;

use anyhow::{Context as _, Result};
use rg_cfg_eval::{CfgEvaluator, CfgExpr};
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax};
use rg_syntax::{
    AstNode as _, SyntaxNode, TextRange,
    ast::{self, HasModuleItem as _},
};
use rg_tt::{
    TopSubtree,
    syntax_bridge::{
        ExpansionSpanMap, syntax_node_to_token_tree_with_span, syntax_range_to_token_tree,
    },
    tt::{Delimiter, DelimiterKind, Leaf, Punct, Spacing, TopSubtreeBuilder},
};

use super::{Selection, Value};
use crate::expander::Invocation;

mod functions;
mod generics;
mod members;
mod property;

pub(super) use self::property::{NodeKind, Property};

/// Parse the written item once. Keep its source map beside the tree so
/// projections can copy a range with the original caller locations.
pub(crate) struct Document<'a> {
    pub(super) call: &'a Invocation<'a>,
    owner: OnceCell<(ast::Item, ExpansionSpanMap)>,
    cfg: Option<CfgEvaluator<'a>>,
}

impl<'a> Document<'a> {
    pub(crate) fn new(call: &'a Invocation<'a>, cfg: Option<CfgEvaluator<'a>>) -> Self {
        Self {
            call,
            owner: OnceCell::new(),
            cfg,
        }
    }

    /// Ordinary token patterns never need this parse. Multiple owner patterns
    /// can inspect the same declaration before an arm matches.
    pub(super) fn owner(&self, tokens: &TopSubtree) -> Result<&ast::Item> {
        if self.owner.get().is_none() {
            let (parse, origins) =
                ExpansionSyntax::parse_token_tree(tokens, ExpansionParseKind::Items);
            anyhow::ensure!(parse.parse_errors().is_empty(), "incomplete expander owner");
            let items =
                ast::MacroItems::cast(parse.syntax_node()).context("expected expander owner")?;
            let item = items.items().next().context("expected an item")?;
            self.owner.set((item, origins)).expect("owner parsed once");
        }
        Ok(&self.owner.get().expect("just parsed the owner").0)
    }

    pub(super) fn range(&self, node: &SyntaxNode, range: TextRange) -> Result<TopSubtree> {
        syntax_range_to_token_tree(node, range, self.call.site, |r| {
            self.owner
                .get()
                .and_then(|(_, origins)| origins.span_for_range(r))
                .unwrap_or(self.call.site)
        })
        .context("incomplete Rust input")
    }

    /// A matcher such as `f.attrs(#[from])` expects a whole attribute. Rebuild
    /// the brackets around `from` even when it came from an active `cfg_attr`.
    pub(super) fn attribute_tokens(&self, meta: &ast::Meta) -> Result<TopSubtree> {
        let mut attr = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.call.site));
        attr.push(Leaf::Punct(Punct {
            char: '#',
            spacing: Spacing::Alone,
            span: self.call.site,
        }));
        attr.open(DelimiterKind::Bracket, self.call.site);
        self.call.append(
            &mut attr,
            &self.range(meta.syntax(), meta.syntax().text_range())?,
        )?;
        attr.close(self.call.site);
        Ok(attr.build())
    }

    pub(super) fn option_tokens(&self, tree: &ast::TokenTree) -> TopSubtree {
        syntax_node_to_token_tree_with_span(tree, &mut |range| {
            self.owner
                .get()
                .and_then(|(_, origins)| origins.span_for_range(range))
                .unwrap_or(self.call.site)
        })
    }

    /// A loop may retain a new list of siblings on every row. Charge for
    /// visiting each declaration, even when cfg hides it from the result.
    fn enabled(&self, node: &impl ast::HasAttrs) -> Result<bool> {
        self.call.spend(1)?;
        Ok(self
            .cfg
            .is_none_or(|cfg| cfg.is_enabled(&CfgExpr::from_attrs(node))))
    }

    fn collect_enabled(
        &self,
        nodes: impl Iterator<Item = impl ast::HasAttrs>,
    ) -> Result<Vec<Value>> {
        let mut values = Vec::new();
        for node in nodes {
            if self.enabled(&node)? {
                values.push(Value::Node(node.syntax().clone()));
            }
        }
        Ok(values)
    }

    /// The attributes a selector can see. For example, with feature `io` enabled,
    /// `#[cfg_attr(feature = "io", from)]` contributes the same `from` as `#[from]`.
    pub(super) fn metas(&self, owner: &SyntaxNode) -> Result<Vec<ast::Meta>> {
        let mut metas = Vec::new();
        for attr in owner.children().filter_map(ast::Attr::cast) {
            let meta = attr.meta().context("incomplete attribute")?;
            self.call.spend(CfgEvaluator::collect_active_metas(
                self.cfg, meta, &mut metas,
            ))?;
        }
        Ok(metas)
    }
    fn optional(&self, part: Option<impl rg_syntax::AstNode>) -> Value {
        part.map(|n| Value::Node(n.syntax().clone()))
            .unwrap_or_else(|| Value::from(self.call.empty()))
    }

    fn fields(&self, node: &SyntaxNode) -> Result<Vec<Value>> {
        match node.children().find_map(ast::FieldList::cast) {
            Some(ast::FieldList::RecordFieldList(list)) => self.collect_enabled(list.fields()),
            Some(ast::FieldList::TupleFieldList(list)) => self.collect_enabled(list.fields()),
            None => Ok(Vec::new()),
        }
    }

    fn variants(&self, node: &SyntaxNode) -> Result<Vec<Value>> {
        let list = node.children().find_map(ast::VariantList::cast);
        self.collect_enabled(list.into_iter().flat_map(|v| v.variants()))
    }

    fn all_fields(&self, node: &SyntaxNode) -> Result<Value> {
        let mut fields = Vec::new();
        if let Some(list) = node.children().find_map(ast::VariantList::cast) {
            for variant in list.variants() {
                if self.enabled(&variant)? {
                    fields.extend(self.fields(variant.syntax())?);
                }
            }
        } else {
            fields = self.fields(node)?;
        }
        Ok(Value::from(Selection::complete(fields)))
    }

    fn attrs(&self, node: &SyntaxNode) -> Result<Value> {
        let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.call.site));
        for attr in node
            .children()
            .filter_map(ast::Attr::cast)
            .filter(|a| a.kind().is_outer())
        {
            self.call.append(
                &mut builder,
                &self.range(attr.syntax(), attr.syntax().text_range())?,
            )?;
        }
        Ok(Value::from(builder.build()))
    }
}
