//! The view of a Rust declaration available to structured rules. It exposes
//! properties such as a field's type and keeps the source locations of tokens
//! that a template copies from the declaration.

use std::{cell::Cell, rc::Rc};

use anyhow::{Context as _, Result};
use rg_cfg_eval::{CfgEvaluator, CfgExpr};
use rg_macro_expand::expander_limits::{ExpansionLimit, MAX_TOKENS};
use rg_syntax::{
    AstNode as _, SyntaxNode, TextRange,
    ast::{self, HasGenericParams as _, HasName as _},
};
use rg_tt::{
    Span, TopSubtree,
    syntax_bridge::{
        ExpansionSpanMap, syntax_node_to_token_tree_with_span, syntax_range_to_token_tree,
    },
    tt::{Delimiter, DelimiterKind, Leaf, Punct, Spacing, TopSubtreeBuilder},
};

use super::{Bindings, Selection};

/// Context shared by every projection and template in one arm evaluation. A projection
/// such as `${field.ty}` reads a parsed node. Its range is in the parsed item, so we
/// use the origin map to recover where each copied token was written.
pub(super) struct Document<'a> {
    pub(super) site: Span,
    origins: &'a ExpansionSpanMap,
    pub(super) defining_crate: Option<(u32, u32)>,
    cfg: Option<CfgEvaluator<'a>>,
    remaining: Cell<usize>,
}

impl<'a> Document<'a> {
    pub(super) fn new(
        site: Span,
        origins: &'a ExpansionSpanMap,
        cfg: Option<CfgEvaluator<'a>>,
        defining_crate: Option<(u32, u32)>,
    ) -> Self {
        Self {
            site,
            origins,
            defining_crate,
            cfg,
            remaining: Cell::new(MAX_TOKENS * 4),
        }
    }

    /// Nested loops can visit the same fields many times. All projections and both
    /// templates draw from one work budget each time we evaluate the arm.
    pub(super) fn spend(&self, count: usize) -> Result<()> {
        self.remaining.set(
            self.remaining
                .get()
                .checked_sub(count)
                .ok_or(ExpansionLimit::Work)?,
        );
        Ok(())
    }

    pub(super) fn append(&self, output: &mut TopSubtreeBuilder, tokens: &TopSubtree) -> Result<()> {
        let view = tokens.view().token_trees();
        self.spend(view.len())?;
        output.extend_with_tt(view);
        Ok(())
    }

    fn range(&self, node: &SyntaxNode, range: TextRange) -> Result<TopSubtree> {
        syntax_range_to_token_tree(node, range, self.site, |r| {
            self.origins.span_for_range(r).unwrap_or(self.site)
        })
        .context("incomplete Rust input")
    }

    /// A matcher such as `f.attrs(#[from])` expects a whole attribute. Rebuild
    /// the brackets around `from` even when it came from an active `cfg_attr`.
    pub(super) fn attribute_tokens(&self, meta: &ast::Meta) -> Result<TopSubtree> {
        let mut attr = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.site));
        attr.push(Leaf::Punct(Punct {
            char: '#',
            spacing: Spacing::Alone,
            span: self.site,
        }));
        attr.open(DelimiterKind::Bracket, self.site);
        self.append(
            &mut attr,
            &self.range(meta.syntax(), meta.syntax().text_range())?,
        )?;
        attr.close(self.site);
        Ok(attr.build())
    }

    pub(super) fn option_tokens(&self, tree: &ast::TokenTree) -> TopSubtree {
        syntax_node_to_token_tree_with_span(tree, &mut |range| {
            self.origins.span_for_range(range).unwrap_or(self.site)
        })
    }

    pub(super) fn empty(&self) -> TopSubtree {
        TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.site)).build()
    }

    fn enabled(&self, node: &impl ast::HasAttrs) -> bool {
        self.cfg
            .is_none_or(|cfg| cfg.is_enabled(&CfgExpr::from_attrs(node)))
    }

    /// The attributes a selector can see. For example, with feature `io` enabled,
    /// `#[cfg_attr(feature = "io", from)]` contributes the same `from` as `#[from]`.
    pub(super) fn metas(&self, owner: &SyntaxNode) -> Result<Vec<ast::Meta>> {
        let mut metas = Vec::new();
        for attr in owner.children().filter_map(ast::Attr::cast) {
            let meta = attr.meta().context("incomplete attribute")?;
            self.spend(CfgEvaluator::collect_active_metas(
                self.cfg, meta, &mut metas,
            ))?;
        }
        Ok(metas)
    }

    /// Given `struct Wrap<T: Clone = String>(T);`, a generated impl needs
    /// `impl<T: Clone>` at its start and `Wrap<T>` as its type. Both forms
    /// come from the same parameter list.
    fn generics(&self, item: ast::Adt, arguments: bool) -> Result<Value> {
        let Some(list) = item.generic_param_list() else {
            return Ok(Value::from(self.empty()));
        };
        let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.site));
        let punct = |c| {
            Leaf::Punct(Punct {
                char: c,
                spacing: Spacing::Alone,
                span: self.site,
            })
        };
        builder.push(punct('<'));
        for (index, param) in list.generic_params().enumerate() {
            if index > 0 {
                builder.push(punct(','));
            }
            let (name, equals) = match &param {
                ast::GenericParam::ConstParam(p) => {
                    (p.name().map(|it| it.syntax().text_range()), p.eq_token())
                }
                ast::GenericParam::TypeParam(p) => {
                    (p.name().map(|it| it.syntax().text_range()), p.eq_token())
                }
                ast::GenericParam::LifetimeParam(p) => {
                    (p.lifetime().map(|it| it.syntax().text_range()), None)
                }
            };
            let range = param.syntax().text_range();
            let selected = if arguments {
                name.context("missing generic parameter name")?
            } else {
                TextRange::new(
                    range.start(),
                    equals.map_or(range.end(), |eq| eq.text_range().start()),
                )
            };
            self.append(&mut builder, &self.range(param.syntax(), selected)?)?;
        }
        builder.push(punct('>'));
        Ok(Value::from(builder.build()))
    }
}

/// What a structured rule has bound so far. A field stays a syntax node so a
/// later step can ask for its type. An option match keeps its named captures in
/// a record. Rendering turns the selected node or capture back into tokens.
#[derive(Clone)]
pub(super) enum Value {
    /// The requested first entry could be in the unread part of its option list.
    Unknown,
    Node(SyntaxNode),
    List(Selection<Self>),
    Record(Bindings),
    Tokens(Rc<TopSubtree>),
}

impl From<TopSubtree> for Value {
    fn from(value: TopSubtree) -> Self {
        Self::Tokens(Rc::new(value))
    }
}

impl Value {
    pub(super) fn tokens(&self, doc: &Document<'_>) -> Result<TopSubtree> {
        match self {
            Self::Node(node) => doc.range(node, node.text_range()),
            Self::Unknown => anyhow::bail!("required option scan is incomplete"),
            Self::Tokens(tokens) => {
                doc.spend(tokens.view().token_trees().len())?;
                Ok((**tokens).clone())
            }
            _ => anyhow::bail!("expected Rust tokens"),
        }
    }

    pub(super) fn list(self) -> Result<Selection<Self>> {
        match self {
            Self::List(items) => Ok(items),
            Self::Unknown => Ok(Selection {
                items: Vec::new(),
                complete: false,
            }),
            _ => anyhow::bail!("expected a list"),
        }
    }

    fn fields(node: &SyntaxNode, doc: &Document<'_>) -> Vec<Self> {
        let list = node.children().find_map(ast::FieldList::cast);
        match list {
            Some(ast::FieldList::RecordFieldList(list)) => list
                .fields()
                .filter(|f| doc.enabled(f))
                .map(|f| Self::Node(f.syntax().clone()))
                .collect(),
            Some(ast::FieldList::TupleFieldList(list)) => list
                .fields()
                .filter(|f| doc.enabled(f))
                .map(|f| Self::Node(f.syntax().clone()))
                .collect(),
            None => Vec::new(),
        }
    }

    /// Resolve one dotted step. For `field.ty` the answer comes from Rust syntax.
    /// For `option.p` it comes from the pattern that bound `p` in that option.
    pub(super) fn property(&self, doc: &Document<'_>, key: &str) -> Result<Self> {
        if let Self::Record(record) = self {
            return record.get(key).cloned().context("missing match capture");
        }
        let Self::Node(node) = self else {
            anyhow::bail!("expected a written declaration or type for {key}")
        };
        let adt = || ast::Adt::cast(node.clone()).context("expected a struct or enum");
        let optional = |part: Option<SyntaxNode>| {
            part.map(Self::Node)
                .unwrap_or_else(|| Self::from(doc.empty()))
        };
        let variants = |item: ast::Enum| {
            item.variant_list()
                .into_iter()
                .flat_map(|l| l.variants())
                .filter(|v| doc.enabled(v))
        };
        Ok(match key {
            "outer_attrs" => {
                let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(doc.site));
                for attr in node
                    .children()
                    .filter_map(ast::Attr::cast)
                    .filter(|a| a.kind().is_outer())
                {
                    doc.append(
                        &mut builder,
                        &doc.range(attr.syntax(), attr.syntax().text_range())?,
                    )?;
                }
                Self::from(builder.build())
            }
            "name" => Self::Node(
                node.children()
                    .find_map(ast::Name::cast)
                    .context("unnamed field or item")?
                    .syntax()
                    .clone(),
            ),
            "vis" => optional(
                node.children()
                    .find_map(ast::Visibility::cast)
                    .map(|v| v.syntax().clone()),
            ),
            "fields" => Self::List(Selection::complete(Self::fields(node, doc))),
            "variants" => Self::List(Selection::complete(
                variants(ast::Enum::cast(node.clone()).context("expected enum")?)
                    .map(|v| Self::Node(v.syntax().clone()))
                    .collect(),
            )),
            "all_fields" => {
                let mut fields = Vec::new();
                if let Some(item) = ast::Enum::cast(node.clone()) {
                    for variant in variants(item) {
                        fields.extend(Self::fields(variant.syntax(), doc));
                    }
                } else {
                    fields = Self::fields(node, doc);
                }
                Self::List(Selection::complete(fields))
            }
            "parent" => Self::Node(
                node.ancestors()
                    .skip(1)
                    .find(|n| {
                        ast::Variant::can_cast(n.kind())
                            || ast::Struct::can_cast(n.kind())
                            || ast::Enum::can_cast(n.kind())
                    })
                    .context("missing field owner")?,
            ),
            "ty" => Self::Node(
                node.children()
                    .find_map(ast::Type::cast)
                    .context("missing field type")?
                    .syntax()
                    .clone(),
            ),
            "last_segment" => optional(
                ast::PathType::cast(node.clone())
                    .and_then(|p| p.path())
                    .and_then(|p| p.segment())
                    .map(|s| s.syntax().clone()),
            ),
            "impl_generics" => doc.generics(adt()?, false)?,
            "type_generics" => doc.generics(adt()?, true)?,
            "where_clause" => optional(adt()?.where_clause().map(|w| w.syntax().clone())),
            "discriminant" => {
                let variant = ast::Variant::cast(node.clone()).context("expected a variant")?;
                match variant.eq_token() {
                    Some(eq) => Self::from(doc.range(
                        node,
                        TextRange::new(eq.text_range().start(), node.text_range().end()),
                    )?),
                    None => Self::from(doc.empty()),
                }
            }
            _ => anyhow::bail!("unknown projection {key}"),
        })
    }
}
