//! Whole headers and individual parameters share the same written ranges.
use anyhow::Result;
use rg_syntax::{
    AstNode as _, SyntaxNode, TextRange,
    ast::{self, HasName as _},
};
use rg_tt::tt::{Delimiter, Leaf, Punct, Spacing, TopSubtreeBuilder};

use super::{Document, Selection, Value};

impl Document<'_> {
    pub(super) fn predicates(&self, node: &SyntaxNode) -> Result<Value> {
        let mut rows = Selection::complete(Vec::new());
        if let Some(clause) = node.children().find_map(ast::WhereClause::cast) {
            rows.complete = self.list_complete(&clause, clause.predicates());
            for predicate in clause.predicates() {
                self.call.spend(1)?;
                rows.items.push(Value::Node(predicate.syntax().clone()));
            }
        }
        Ok(Value::from(rows))
    }

    pub(super) fn parameters(&self, node: &SyntaxNode) -> Result<Value> {
        let Some(list) = node.children().find_map(ast::GenericParamList::cast) else {
            return Ok(Value::from(Selection::complete(Vec::new())));
        };
        Ok(Value::from(
            self.collect_enabled(&list, list.generic_params())?,
        ))
    }

    /// Given `struct Wrap<T: Clone = String>(T);`, a generated impl needs
    /// `impl<T: Clone>` at its start and `Wrap<T>` as its type. Both forms
    /// come from the same parameter list.
    pub(super) fn generics(&self, item: &SyntaxNode, arguments: bool) -> Result<Value> {
        let Some(list) = item.children().find_map(ast::GenericParamList::cast) else {
            return Ok(Value::from(self.call.empty()));
        };
        if self.has_error(list.syntax().text_range()) {
            return Ok(Value::Unknown);
        }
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
                let Some(name) = name else {
                    return Ok(Value::Unknown);
                };
                name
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
