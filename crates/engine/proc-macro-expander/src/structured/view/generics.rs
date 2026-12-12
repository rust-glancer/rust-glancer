//! Whole headers and individual parameters share the same written ranges.
use anyhow::{Context as _, Result};
use rg_syntax::{
    AstNode as _, SyntaxNode, TextRange,
    ast::{self, HasName as _},
};
use rg_tt::tt::{Delimiter, Leaf, Punct, Spacing, TopSubtreeBuilder};

use super::{Document, Selection, Value};

impl Document<'_> {
    pub(super) fn predicates(&self, node: &SyntaxNode) -> Result<Value> {
        let mut rows = Vec::new();
        if let Some(clause) = node.children().find_map(ast::WhereClause::cast) {
            for predicate in clause.predicates() {
                self.call.spend(1)?;
                rows.push(Value::Node(predicate.syntax().clone()));
            }
        }
        Ok(Value::from(Selection::complete(rows)))
    }

    pub(super) fn parameters(&self, node: &SyntaxNode) -> Result<Value> {
        let list = node.children().find_map(ast::GenericParamList::cast);
        let params = list.into_iter().flat_map(|list| list.generic_params());
        Ok(Value::from(Selection::complete(
            self.collect_enabled(params)?,
        )))
    }

    /// Given `struct Wrap<T: Clone = String>(T);`, a generated impl needs
    /// `impl<T: Clone>` at its start and `Wrap<T>` as its type. Both forms
    /// come from the same parameter list.
    pub(super) fn generics(&self, item: &SyntaxNode, arguments: bool) -> Result<Value> {
        let Some(list) = item.children().find_map(ast::GenericParamList::cast) else {
            return Ok(Value::from(self.call.empty()));
        };
        let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.call.site));
        let punct = |c| {
            Leaf::Punct(Punct {
                char: c,
                spacing: Spacing::Alone,
                span: self.call.site,
            })
        };
        builder.push(punct('<'));
        let mut first = true;
        for param in list.generic_params() {
            if !self.enabled(&param)? {
                continue;
            }
            if !first {
                builder.push(punct(','));
            }
            first = false;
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
            self.call
                .append(&mut builder, &self.range(param.syntax(), selected)?)?;
        }
        if first {
            return Ok(Value::from(self.call.empty()));
        }
        builder.push(punct('>'));
        Ok(Value::from(builder.build()))
    }
}
