//! A match picks one alternative for a template or for the whole attribute.
//! A pattern can bind tokens for its branch. A condition can only decide
//! whether to take a branch.

use anyhow::Result;
use proc_macro2::Delimiter;
use rg_tt::{Span, TopSubtree};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
    token::Brace,
};

use super::{
    Bindings, CapturePattern, Document, SelectionDecision, Value,
    clauses::Guard,
    projection::Projection,
    scope::Scope,
    template::{RenderMode, Template},
};
use crate::{descriptions::DescriptionNames, language::group};

#[derive(Debug)]
pub(super) enum Choice<T> {
    One(T),
    Patterns {
        subject: Projection,
        arms: Vec<(CapturePattern, T)>,
        fallback: T,
    },
    Guards {
        arms: Vec<(Guard, T)>,
        fallback: T,
    },
}

impl<T> Choice<T> {
    pub(super) fn parse(
        input: ParseStream<'_>,
        span: Span,
        value: impl Fn(ParseStream<'_>) -> syn::Result<T>,
    ) -> syn::Result<Self> {
        if !input.peek(Token![match]) {
            return value(input).map(Self::One);
        }
        input.parse::<Token![match]>()?;
        if input.peek(Brace) {
            let (arms, fallback) = Self::arms(input, |i| Guard::parse(i, span), value)?;
            Ok(Self::Guards { arms, fallback })
        } else {
            let subject = Projection::parse(input, span)?;
            let (arms, fallback) = Self::arms(input, |i| CapturePattern::parse(i, span), value)?;
            Ok(Self::Patterns {
                subject,
                arms,
                fallback,
            })
        }
    }

    fn arms<K>(
        input: ParseStream<'_>,
        test: impl Fn(ParseStream<'_>) -> syn::Result<K>,
        value: impl Fn(ParseStream<'_>) -> syn::Result<T>,
    ) -> syn::Result<(Vec<(K, T)>, T)> {
        (|arms: ParseStream| {
            let mut cases = Vec::new();
            while !arms.is_empty() {
                if arms.peek(Token![_]) {
                    arms.parse::<Token![_]>()?;
                    arms.parse::<Token![=>]>()?;
                    let fallback = value(arms)?;
                    arms.parse::<Token![;]>()?;
                    if !arms.is_empty() {
                        return Err(arms.error("default arm must be last"));
                    }
                    return Ok((cases, fallback));
                }
                let key = test(arms)?;
                arms.parse::<Token![=>]>()?;
                cases.push((key, value(arms)?));
                arms.parse::<Token![;]>()?;
            }
            Err(arms.error("expected a final default arm"))
        })
        .parse2(group(input, Delimiter::Brace)?)
    }

    pub(super) fn check(
        &mut self,
        scope: &mut Scope,
        check: impl Fn(&mut T, &mut Scope) -> Result<()>,
    ) -> Result<()> {
        match self {
            Self::One(value) => check(value, scope),
            Self::Patterns {
                subject,
                arms,
                fallback,
            } => {
                subject.check(scope)?.require_tokens()?;
                for (pattern, body) in arms {
                    scope.local(|scope| {
                        subject.narrow(scope, pattern);
                        pattern.bind(scope);
                        check(body, scope)
                    })?;
                }
                check(fallback, scope)
            }
            Self::Guards { arms, fallback } => {
                for (guard, body) in arms {
                    guard.check(scope)?;
                    check(body, scope)?;
                }
                check(fallback, scope)
            }
        }
    }

    /// `None` means the decision depends on input we could not read.
    /// For example, in `@custom, skip` we don't know whether an earlier
    /// option overrules `skip`. Even the fallback would be speculative.
    pub(super) fn evaluate<R>(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        render: impl FnOnce(&T, &Bindings) -> Result<R>,
    ) -> Result<Option<R>> {
        let chosen = match self {
            Self::One(value) => value,
            Self::Patterns {
                subject,
                arms,
                fallback,
            } => {
                let subject = subject.get(doc, bindings)?;
                if matches!(subject, Value::Unknown) {
                    return Ok(None);
                }
                let tokens = subject.tokens(doc)?;
                for (pattern, body) in arms {
                    doc.call.spend(tokens.view().token_trees().len() + 1)?;
                    if let Some(captures) = pattern.captures(&tokens, doc)? {
                        let mut local = bindings.fork(doc)?;
                        local.values.extend(captures);
                        return render(body, &local).map(Some);
                    }
                }
                fallback
            }
            Self::Guards { arms, fallback } => {
                for (guard, body) in arms {
                    match guard.decide(doc, bindings)? {
                        SelectionDecision::Yes => return render(body, bindings).map(Some),
                        SelectionDecision::No => {}
                        SelectionDecision::Unknown => return Ok(None),
                    }
                }
                fallback
            }
        };
        render(chosen, bindings).map(Some)
    }
}

impl Choice<Template> {
    pub(super) fn template(
        input: ParseStream<'_>,
        span: Span,
        reads: Option<&DescriptionNames>,
    ) -> syn::Result<Self> {
        Self::parse(input, span, |input| {
            Template::parse(group(input, Delimiter::Brace)?, span, reads)
                .map_err(|e| input.error(e))
        })
    }

    pub(super) fn render(
        &self,
        doc: &Document<'_>,
        row: &Bindings,
        mode: RenderMode,
    ) -> Result<Option<TopSubtree>> {
        Ok(self
            .evaluate(doc, row, |template, local| {
                template.render(doc, local, mode)
            })?
            .flatten())
    }
}
