//! Whole headers and individual parameters share the same written ranges.
use anyhow::Result;
use rg_syntax::{
    AstNode as _, SyntaxNode, TextRange,
    ast::{self, HasName as _},
};
use rg_tt::tt::{
    Delimiter, Ident, Leaf, Punct, Spacing, TokenTreesView, TopSubtreeBuilder, TtElement,
};

use super::{Document, Selection, Value};
use crate::expander::Invocation;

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

    /// For `struct Wrap<T: Clone = String>(T);` we need `<T: Clone>` on an
    /// impl and `Wrap<T>` for the type. Use the same written token ranges for
    /// both, even when the rule inserts its own parameters.
    pub(super) fn header(
        &self,
        item: &SyntaxNode,
        kind: Header,
        extra: TokenTreesView<'_>,
    ) -> Result<Value> {
        let mut output = HeaderBuilder::new(self.call, kind);
        if kind == Header::Where {
            let clause = item.children().find_map(ast::WhereClause::cast);
            if extra.is_empty() {
                return Ok(self.optional(clause));
            }
            output.append(extra)?;
            if let Some(clause) = clause {
                if self.has_error(clause.syntax().text_range()) {
                    return Ok(Value::Unknown);
                }
                // Copy the whole tail after `where`. This retains the caller's
                // commas and their locations, including a possible final comma.
                if let Some(first) = clause.predicates().next() {
                    let range = TextRange::new(
                        first.syntax().text_range().start(),
                        clause.syntax().text_range().end(),
                    );
                    let written = self.range(clause.syntax(), range)?;
                    output.append(written.view().token_trees())?;
                }
            }
            return Ok(output.finish());
        }

        if kind == Header::Owner {
            let Some(name) = item.children().find_map(ast::Name::cast) else {
                return Ok(Value::Unknown);
            };
            let name = self.range(name.syntax(), name.syntax().text_range())?;
            self.call.append(&mut output.tokens, &name)?;
        }
        let list = item.children().find_map(ast::GenericParamList::cast);
        if list
            .as_ref()
            .is_some_and(|l| self.has_error(l.syntax().text_range()))
        {
            return Ok(Value::Unknown);
        }

        // Only leading lifetimes move before the caller's parameters. Keep
        // everything from the first type or const together. A comma inside
        // `T: Trait<A, B>` must never separate two additions.
        let mut tail = extra.iter();
        let start = tail.savepoint();
        while matches!(
            tail.peek(),
            Some(TtElement::Leaf(Leaf::Punct(Punct { char: '\'', .. })))
        ) {
            tail.by_ref().any(HeaderBuilder::is_comma);
        }
        output.append(tail.from_savepoint(start))?;
        for param in list.into_iter().flat_map(|list| list.generic_params()) {
            if !self.enabled(&param)? {
                continue;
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
            let selected = if matches!(kind, Header::Type | Header::Owner) {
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
            let written = self.range(param.syntax(), selected)?;
            output.append(written.view().token_trees())?;
        }
        output.append(tail.remaining())?;
        Ok(output.finish())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Header {
    Impl,
    Type,
    Owner,
    Where,
}

/// The rule can emit zero or many entries at once, with or without a final
/// comma. Add punctuation only between fragments and omit empty headers.
struct HeaderBuilder<'a> {
    call: &'a Invocation<'a>,
    kind: Header,
    tokens: TopSubtreeBuilder,
    started: bool,
    needs_comma: bool,
}

impl<'a> HeaderBuilder<'a> {
    fn new(call: &'a Invocation<'a>, kind: Header) -> Self {
        Self {
            call,
            kind,
            tokens: TopSubtreeBuilder::new(Delimiter::invisible_spanned(call.site)),
            started: false,
            needs_comma: false,
        }
    }

    fn append(&mut self, part: TokenTreesView<'_>) -> Result<()> {
        if part.is_empty() {
            return Ok(());
        }
        self.call.spend(part.len())?;
        if !self.started {
            self.started = true;
            if self.kind == Header::Where {
                self.tokens
                    .push(Leaf::Ident(Ident::new("where", self.call.site)));
            } else {
                self.punct('<');
            }
        } else if self.needs_comma {
            self.punct(',');
        }
        self.tokens.extend_with_tt(part);
        self.needs_comma = !part.iter().last().is_some_and(Self::is_comma);
        Ok(())
    }

    fn is_comma(token: TtElement<'_>) -> bool {
        matches!(token, TtElement::Leaf(Leaf::Punct(Punct { char: ',', .. })))
    }

    fn punct(&mut self, c: char) {
        self.tokens.push(Leaf::Punct(Punct {
            char: c,
            spacing: Spacing::Alone,
            span: self.call.site,
        }));
    }

    fn finish(mut self) -> Value {
        if self.started && self.kind != Header::Where {
            self.punct('>');
        }
        Value::from(self.tokens.build())
    }
}
