//! The view of a Rust declaration available to structured rules. It exposes
//! properties such as a field's type and keeps the source locations of tokens
//! that a template copies from the declaration.

use std::cell::OnceCell;

use anyhow::{Context as _, Result};
use rg_cfg_eval::CfgEvaluator;
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax};
use rg_syntax::{
    AstNode, Parse, SyntaxNode, T, TextRange,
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
use crate::{ExpanderInput, expander::Invocation};

mod functions;
mod generics;
mod members;
mod property;

pub(super) use self::property::{NodeKind, Property};

/// The item, its parser errors and the source locations of tokens all use
/// offsets in the same parsed token tree.
#[derive(Debug)]
struct ParsedOwner {
    item: ast::Item,
    parse: Parse<SyntaxNode>,
    origins: ExpansionSpanMap,
}

pub(crate) struct Document<'a> {
    pub(super) call: &'a Invocation<'a>,
    owner: OnceCell<ParsedOwner>,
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
    pub(super) fn owner(&self) -> Result<&ast::Item> {
        if self.owner.get().is_none() {
            let tokens = match self.call.input {
                ExpanderInput::Derive(owner) | ExpanderInput::Attribute { owner, .. } => owner,
                ExpanderInput::Function(_) => anyhow::bail!("expected item"),
            };
            let (parse, origins) =
                ExpansionSyntax::parse_token_tree(tokens, ExpansionParseKind::Items);
            let items =
                ast::MacroItems::cast(parse.syntax_node()).context("expected expander owner")?;
            // An unfinished body like `{ request. }` still leaves us a function
            // with a usable signature. Make sure recovery didn't split the input
            // into several items before matching the rule against it.
            let item = items
                .items()
                .next()
                .filter(|item| item.syntax().text_range() == items.syntax().text_range())
                .context("expected one item")?;
            self.owner
                .set(ParsedOwner {
                    item,
                    parse,
                    origins,
                })
                .expect("owner parsed once");
        }
        Ok(&self.owner.get().expect("just parsed the owner").item)
    }

    /// The token tree parser records errors in order, at the end of the
    /// tokens consumed so far. In `fn f() -> {}` the missing type belongs
    /// to `->`, even though the body starts at the same offset.
    fn has_error(&self, range: TextRange) -> bool {
        let errors = self.owner.get().expect("parsed owner").parse.parse_errors();
        let next = errors.partition_point(|error| error.range().start() <= range.start());
        errors
            .get(next)
            .is_some_and(|error| error.range().start() <= range.end())
    }

    fn project_range(&self, node: &SyntaxNode, range: TextRange) -> Result<Value> {
        if self.has_error(range) {
            return Ok(Value::Unknown);
        }
        Ok(Value::from(self.range(node, range)?))
    }

    /// A missing colon in `fn f(request)` is reported at the end of `request`.
    /// The parser has already recognized the name. For a larger fragment, such
    /// as a pattern or type, check whether it parses on its own before copying it.
    pub(super) fn node_tokens(&self, node: &SyntaxNode) -> Result<Option<TopSubtree>> {
        let range = node.text_range();
        if !self.has_error(range) || ast::Name::can_cast(node.kind()) {
            return self.range(node, range).map(Some);
        }
        let kind = if ast::Pat::can_cast(node.kind()) {
            ExpansionParseKind::Pattern
        } else if ast::Type::can_cast(node.kind()) {
            ExpansionParseKind::Type
        } else {
            return Ok(None);
        };
        let tokens = self.range(node, range)?;
        self.call.spend(tokens.view().token_trees().len())?;
        let (parse, _) = ExpansionSyntax::parse_token_tree(&tokens, kind);
        Ok(parse.parse_errors().is_empty().then_some(tokens))
    }

    fn range(&self, node: &SyntaxNode, range: TextRange) -> Result<TopSubtree> {
        syntax_range_to_token_tree(node, range, self.call.site, |r| {
            self.owner
                .get()
                .and_then(|owner| owner.origins.span_for_range(r))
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
                .and_then(|owner| owner.origins.span_for_range(range))
                .unwrap_or(self.call.site)
        })
    }

    /// A loop may retain a new list of siblings on every row. Charge for
    /// visiting each declaration, even when cfg hides it from the result.
    fn enabled(&self, node: &impl ast::HasAttrs) -> Result<bool> {
        self.call.spend(1)?;
        Ok(self.cfg.is_none_or(|cfg| cfg.is_syntax_enabled(node)))
    }

    fn collect_enabled(
        &self,
        list: &impl AstNode,
        nodes: impl Iterator<Item = impl ast::HasAttrs> + Clone,
    ) -> Result<Selection<Value>> {
        let complete = self.list_complete(list, nodes.clone());
        let mut items = Vec::new();
        for node in nodes {
            if self.enabled(&node)? {
                items.push(Value::Node(node.syntax().clone()));
            }
        }
        Ok(Selection { items, complete })
    }

    /// In `(a: A, b:)` we still know there are two parameters. In `(a: A, ,)`
    /// the parser couldn't form a row at all. Keep the known rows for reads,
    /// but don't use the shorter list to generate Rust or prove a count.
    fn list_complete(&self, list: &impl AstNode, rows: impl Iterator<Item = impl AstNode>) -> bool {
        let range = list.syntax().text_range();
        if !self.has_error(range) {
            return true;
        }
        let mut end = range.start();
        // Only a recognized row can account for an error. For example, a
        // dangling attribute in `(a: A, #[cfg(test)])` is a child of the list.
        for row in rows {
            let row = row.syntax().text_range();
            if self.has_error(TextRange::new(end, row.start())) {
                return false;
            }
            end = row.end();
        }
        !self.has_error(TextRange::new(end, range.end()))
    }

    /// The attributes a selector can see. For example, with feature `io` enabled,
    /// `#[cfg_attr(feature = "io", from)]` contributes the same `from` as `#[from]`.
    pub(super) fn metas(&self, owner: &SyntaxNode) -> Result<Selection<ast::Meta>> {
        let mut metas = Selection::complete(Vec::new());
        for attr in owner.children().filter_map(ast::Attr::cast) {
            let Some(meta) = attr
                .meta()
                .filter(|_| !self.has_error(attr.syntax().text_range()))
            else {
                self.call.spend(1)?;
                metas.complete = false;
                continue;
            };
            self.call.spend(CfgEvaluator::collect_active_metas(
                self.cfg,
                meta,
                &mut metas.items,
            ))?;
        }
        Ok(metas)
    }

    fn optional(&self, part: Option<impl AstNode>) -> Value {
        part.map(|n| Value::Node(n.syntax().clone()))
            .unwrap_or_else(|| Value::from(self.call.empty()))
    }

    /// An absent optional part, such as a function's return clause, is
    /// represented by empty tokens. After `->`, a type is required.
    fn required(part: Option<impl AstNode>) -> Value {
        part.map_or(Value::Unknown, |n| Value::Node(n.syntax().clone()))
    }

    /// `type Item;` has no value. In `type Item = ;` the value is missing.
    fn assigned(&self, node: &SyntaxNode, part: Option<impl AstNode>) -> Value {
        if node.children_with_tokens().any(|t| t.kind() == T![=]) {
            Self::required(part.filter(|p| !p.syntax().text_range().is_empty()))
        } else {
            Value::from(self.call.empty())
        }
    }

    fn fields(&self, node: &SyntaxNode) -> Result<Selection<Value>> {
        let Some(list) = node.children().find_map(ast::FieldList::cast) else {
            // `struct S` could still become a record or tuple struct.
            let complete =
                ast::Struct::cast(node.clone()).is_none_or(|s| s.semicolon_token().is_some());
            return Ok(Selection {
                items: Vec::new(),
                complete,
            });
        };
        match list {
            ast::FieldList::RecordFieldList(list) => self.collect_enabled(&list, list.fields()),
            ast::FieldList::TupleFieldList(list) => self.collect_enabled(&list, list.fields()),
        }
    }

    fn variants(&self, node: &SyntaxNode) -> Result<Value> {
        let Some(list) = node.children().find_map(ast::VariantList::cast) else {
            return Ok(Value::Unknown);
        };
        Ok(Value::from(self.collect_enabled(&list, list.variants())?))
    }

    fn all_fields(&self, node: &SyntaxNode) -> Result<Value> {
        if ast::Struct::can_cast(node.kind()) {
            return Ok(Value::from(self.fields(node)?));
        }
        let Some(list) = node.children().find_map(ast::VariantList::cast) else {
            return Ok(Value::Unknown);
        };
        let mut fields = Selection {
            items: Vec::new(),
            complete: self.list_complete(&list, list.variants()),
        };
        for variant in list.variants() {
            if self.enabled(&variant)? {
                let row = self.fields(variant.syntax())?;
                fields.complete &= row.complete;
                fields.items.extend(row.items);
            }
        }
        Ok(Value::from(fields))
    }

    fn attrs(&self, node: &SyntaxNode) -> Result<Value> {
        let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.call.site));
        for attr in node
            .children()
            .filter_map(ast::Attr::cast)
            .filter(|a| a.kind().is_outer())
        {
            if self.has_error(attr.syntax().text_range()) {
                return Ok(Value::Unknown);
            }
            self.call.append(
                &mut builder,
                &self.range(attr.syntax(), attr.syntax().text_range())?,
            )?;
        }
        Ok(Value::from(builder.build()))
    }
}
