//! A clause extends one set of bindings, filters it, or creates several
//! new sets. A guard tests for a match without exporting its bindings.

use anyhow::Result;
use proc_macro2::Delimiter;
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
    token::{Brace, Bracket, Paren},
};

use super::{
    Bindings, CapturePattern, Document, Selection, SelectionDecision, Value,
    choice::Choice,
    projection::Projection,
    scope::{Scope, Shape},
    template::{RenderMode, Template},
};
use crate::language::{RuleContext, group, word};

mod kw {
    syn::custom_keyword!(when);
    syn::custom_keyword!(select);
}

#[derive(Debug)]
enum Quantifier {
    Any,
    None,
}

#[derive(Debug)]
enum GuardSource {
    Projection(Projection),
    Clauses(Clauses),
}

#[derive(Debug)]
pub(super) struct Guard {
    quantifier: Quantifier,
    source: GuardSource,
}

impl Guard {
    pub(super) fn parse(input: ParseStream<'_>, context: RuleContext<'_>) -> syn::Result<Self> {
        input.parse::<kw::when>()?;
        let quantifier = match word(input)?.as_str() {
            "any" => Quantifier::Any,
            "none" => Quantifier::None,
            _ => return Err(input.error("expected any or none")),
        };
        let source = if input.peek(Brace) {
            let clauses = (|i: ParseStream| Clauses::parse_selection(i, context))
                .parse2(group(input, Delimiter::Brace)?)?;
            GuardSource::Clauses(clauses)
        } else {
            GuardSource::Projection(Projection::parse(input, context)?)
        };
        Ok(Self { quantifier, source })
    }

    pub(super) fn check(&mut self, scope: &mut Scope) -> Result<()> {
        match &mut self.source {
            GuardSource::Projection(path) => {
                path.check(scope)?.element()?;
                Ok(())
            }
            GuardSource::Clauses(clauses) => scope.local(|scope| clauses.check(scope)),
        }
    }

    pub(super) fn decide(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
    ) -> Result<SelectionDecision> {
        doc.call.spend(1)?;
        let decision = match &self.source {
            GuardSource::Projection(path) => path.get(doc, bindings)?.list()?.has_match(),
            GuardSource::Clauses(clauses) => clauses.rows(doc, bindings)?.has_match(),
        };
        Ok(match (&self.quantifier, decision) {
            (Quantifier::None, SelectionDecision::Yes) => SelectionDecision::No,
            (Quantifier::None, SelectionDecision::No) => SelectionDecision::Yes,
            (_, decision) => decision,
        })
    }
}

/// A plain binding keeps its value as is. A `select` runs the same clauses
/// as an output block but keeps one value per row. For example,
/// `select { for f in s.fields when none f.attrs(skip) yield f }` lets
/// later clauses inspect the original fields, including their attributes.
#[derive(Debug)]
enum BindingSource {
    Projection(Projection),
    Select { clauses: Clauses, value: Projection },
}

impl BindingSource {
    fn parse(input: ParseStream<'_>, context: RuleContext<'_>) -> syn::Result<Self> {
        if !input.peek(kw::select) || !input.peek2(Brace) {
            return Projection::parse(input, context).map(Self::Projection);
        }
        input.parse::<kw::select>()?;
        (|body: ParseStream| {
            let clauses = Clauses::parse_selection(body, context)?;
            body.parse::<Token![yield]>()?;
            let value = Projection::parse(body, context)?;
            Ok(Self::Select { clauses, value })
        })
        .parse2(group(input, Delimiter::Brace)?)
    }

    fn check(&mut self, scope: &mut Scope) -> Result<Shape> {
        match self {
            Self::Projection(path) => path.check(scope),
            Self::Select { clauses, value } => scope.local(|scope| {
                clauses.check(scope)?;
                let element = value.check(scope)?;
                anyhow::ensure!(
                    !matches!(element, Shape::List(_)),
                    "yield expects one value per row, use for to visit a selection"
                );
                Ok(Shape::List(Box::new(element)))
            }),
        }
    }

    fn get(&self, doc: &Document<'_>, bindings: &Bindings) -> Result<Value> {
        match self {
            Self::Projection(path) => path.get(doc, bindings),
            Self::Select { clauses, value } => {
                let rows = clauses.rows(doc, bindings)?;
                doc.call.spend(rows.items.len())?;
                let mut items = Vec::with_capacity(rows.items.len());
                let mut complete = rows.complete;
                for row in rows.items {
                    // An unfinished entry in this row cannot contribute a
                    // value, but independent rows can still supply reads.
                    match value.get(doc, &row)? {
                        Value::Unknown => complete = false,
                        item => items.push(item),
                    }
                }
                Ok(Value::from(Selection { items, complete }))
            }
        }
    }
}

#[derive(Debug)]
enum Clause {
    For(String, Projection),
    List(Vec<String>, BindingSource),
    Pattern(CapturePattern, Projection),
    Bind(String, BindingSource),
    Render(String, Choice<Template>),
    When(Guard),
}

#[derive(Debug)]
pub(super) struct Clauses(Vec<Clause>);

impl Clauses {
    // A template can start directly with a match. A selection needs at
    // least one clause to say which values or conditions it considers.
    fn parse_selection(input: ParseStream<'_>, context: RuleContext<'_>) -> syn::Result<Self> {
        let clauses = Self::parse(input, context)?;
        if clauses.0.is_empty() {
            return Err(input.error("empty selection"));
        }
        Ok(clauses)
    }

    pub(super) fn parse(input: ParseStream<'_>, context: RuleContext<'_>) -> syn::Result<Self> {
        let mut clauses = Vec::new();
        while input.peek(Token![for]) || input.peek(Token![let]) || input.peek(kw::when) {
            if input.peek(kw::when) {
                clauses.push(Clause::When(Guard::parse(input, context)?));
                continue;
            }
            if input.peek(Token![for]) {
                input.parse::<Token![for]>()?;
                let name = context.binding(input)?;
                input.parse::<Token![in]>()?;
                clauses.push(Clause::For(name, Projection::parse(input, context)?));
                continue;
            }

            input.parse::<Token![let]>()?;
            let clause = if input.peek(Paren) {
                let pattern = CapturePattern::parse(input, context)?;
                input.parse::<Token![=]>()?;
                Clause::Pattern(pattern, Projection::parse(input, context)?)
            } else if input.peek(Bracket) {
                let names = (|list: ParseStream| {
                    let mut names = Vec::new();
                    while !list.is_empty() {
                        names.push(if list.peek(Token![_]) {
                            list.parse::<Token![_]>()?;
                            "_".into()
                        } else {
                            context.binding(list)?
                        });
                        if !list.is_empty() {
                            list.parse::<Token![,]>()?;
                        }
                    }
                    Ok(names)
                })
                .parse2(group(input, Delimiter::Bracket)?)?;
                input.parse::<Token![=]>()?;
                Clause::List(names, BindingSource::parse(input, context)?)
            } else {
                let name = context.binding(input)?;
                input.parse::<Token![=]>()?;
                if input.peek(Brace) || input.peek(Token![match]) {
                    Clause::Render(name, Choice::template(input, context, None)?)
                } else {
                    Clause::Bind(name, BindingSource::parse(input, context)?)
                }
            };
            clauses.push(clause);
        }
        Ok(Self(clauses))
    }

    pub(super) fn check(&mut self, scope: &mut Scope) -> Result<()> {
        for clause in &mut self.0 {
            match clause {
                Clause::For(name, selection) => {
                    let element = selection.check(scope)?.element()?;
                    scope.bind(name, element);
                }
                Clause::List(names, selection) => {
                    let element = selection.check(scope)?.element()?;
                    for (index, name) in names.iter().enumerate() {
                        if name == "_" {
                            continue;
                        }
                        anyhow::ensure!(
                            !names[..index].contains(name),
                            "duplicate list binding {name}"
                        );
                        scope.bind(name, element.clone());
                    }
                }
                Clause::Pattern(pattern, subject) => {
                    subject.check(scope)?.require_tokens()?;
                    subject.narrow(scope, pattern);
                    pattern.bind(scope);
                }
                Clause::Bind(name, source) => {
                    let shape = source.check(scope)?;
                    scope.bind(name, shape);
                }
                Clause::Render(name, value) => {
                    value.check(scope, Template::check)?;
                    scope.bind(name, Shape::Tokens);
                }
                Clause::When(guard) => guard.check(scope)?,
            }
        }
        Ok(())
    }

    /// `for field in item.fields` gives each field its own row. Later clauses
    /// test each row with that field still bound. An unread tail can hide
    /// more rows even when we already know some of the answers.
    pub(super) fn rows(
        &self,
        doc: &Document<'_>,
        initial: &Bindings,
    ) -> Result<Selection<Bindings>> {
        let mut rows = Selection::complete(vec![initial.fork(doc)?]);
        for clause in &self.0 {
            let mut next = Vec::new();
            for mut row in rows.items {
                doc.call.spend(1)?;
                match clause {
                    Clause::For(name, selection) => {
                        let values = selection.get(doc, &row)?.list()?;
                        rows.complete &= values.complete;
                        for value in &values.items {
                            let mut child = row.fork(doc)?;
                            child.values.insert(name.clone(), value.clone());
                            next.push(child);
                        }
                        continue;
                    }
                    Clause::List(names, selection) => {
                        let values = selection.get(doc, &row)?.list()?;
                        match values.matches_count(names.len()) {
                            SelectionDecision::Yes => {
                                for (name, value) in names.iter().zip(&values.items) {
                                    if name != "_" {
                                        row.values.insert(name.clone(), value.clone());
                                    }
                                }
                            }
                            SelectionDecision::No => continue,
                            SelectionDecision::Unknown => {
                                rows.complete = false;
                                continue;
                            }
                        }
                    }
                    Clause::Pattern(pattern, subject) => {
                        let Some(tokens) = subject.get(doc, &row)?.tokens(doc)? else {
                            rows.complete = false;
                            continue;
                        };
                        doc.call.spend(tokens.view().token_trees().len())?;
                        let Some(captures) = pattern.captures(&tokens, doc)? else {
                            continue;
                        };
                        row.values.extend(captures);
                    }
                    Clause::Bind(name, source) => {
                        let value = source.get(doc, &row)?;
                        row.values.insert(name.clone(), value);
                    }
                    Clause::Render(name, expression) => {
                        let Some(value) = expression.render(doc, &row, RenderMode::Tokens)? else {
                            rows.complete = false;
                            continue;
                        };
                        row.values.insert(name.clone(), Value::from(value));
                    }
                    Clause::When(guard) => match guard.decide(doc, &row)? {
                        SelectionDecision::Yes => {}
                        SelectionDecision::No => continue,
                        SelectionDecision::Unknown => {
                            rows.complete = false;
                            continue;
                        }
                    },
                }
                next.push(row);
            }
            rows.items = next;
        }
        Ok(rows)
    }
}
