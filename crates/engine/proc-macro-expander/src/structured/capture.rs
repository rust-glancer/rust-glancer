//! The rule language adds one fragment to the Rust matcher. `$args:tokens`
//! matches `$($args:tt)*`, but the template sees a single sequence of tokens.

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter, Group, TokenStream, TokenTree};
use quote::quote;
use rg_macro_expand::{ExpanderCapture, ExpanderCaptures, ExpanderMatcher, MatcherInput};
use rg_tt::{Span, TopSubtree};
use syn::parse::ParseStream;

use super::{
    Captures, Document, Value,
    scope::{Fields, MatcherGroup, Scope},
};
use crate::{
    language::{RuleContext, RuleLocation, group},
    tokens,
};

#[derive(Default)]
pub(super) struct Matcher {
    pub(super) pattern: TokenStream,
    pub(super) fields: Fields,
    path: Vec<MatcherGroup>,
    next_group: usize,
    pub(super) has_tail: bool,
}

impl Matcher {
    pub(super) fn parse(tokens: TokenStream) -> Result<Self> {
        let mut matcher = Self::default();
        matcher.pattern = matcher.lower(tokens, true)?;
        Ok(matcher)
    }

    /// At the top level of an entry, a `:tokens` capture would swallow
    /// the separator and all subsequent entries.
    pub(super) fn entry(tokens: TokenStream, span: Span) -> Result<CapturePattern> {
        let mut matcher = Self::default();
        matcher.pattern = matcher.lower(tokens, false)?;
        matcher.compile(span)
    }

    pub(super) fn compile(self, span: Span) -> Result<CapturePattern> {
        let mut input = self.pattern.clone().into_iter();
        let literal = match (input.next(), input.next()) {
            (Some(TokenTree::Ident(id)), None) => Some(id.to_string()),
            _ => None,
        };
        Ok(CapturePattern {
            literal,
            matcher: ExpanderMatcher::compile(&tokens::token_tree(self.pattern, span)?)?,
            fields: self.fields,
        })
    }

    /// Preserve the Rust pattern. The one extra fragment, `$args:tokens`,
    /// consumes the rest of its group and produces a single token sequence.
    fn lower(&mut self, stream: TokenStream, can_take_rest: bool) -> Result<TokenStream> {
        let mut input = stream.into_iter().collect::<Vec<_>>().into_iter();
        let mut pattern = TokenStream::new();
        while let Some(token) = input.next() {
            match token {
                TokenTree::Punct(dollar) if dollar.as_char() == '$' => match input.next() {
                    Some(TokenTree::Ident(name)) => {
                        let colon = input.next().context("expected a capture fragment")?;
                        let fragment = input.next().context("expected a capture fragment")?;
                        anyhow::ensure!(
                            matches!(&colon, TokenTree::Punct(p) if p.as_char() == ':'),
                            "expected a capture fragment"
                        );
                        let tail = matches!(&fragment, TokenTree::Ident(f) if f == "tokens");
                        if tail {
                            anyhow::ensure!(
                                can_take_rest && input.len() == 0,
                                "tokens capture {name} must end its group"
                            );
                            self.has_tail = true;
                            pattern.extend(quote!($( $ #name : tt )*));
                        } else {
                            pattern.extend(quote!($ #name #colon #fragment));
                        }
                        if self
                            .fields
                            .insert(name.to_string(), self.path.clone())
                            .is_some()
                        {
                            return Err(anyhow::anyhow!("duplicate matcher capture {name}"))
                                .context(RuleLocation::new(name.span()));
                        }
                    }
                    Some(TokenTree::Group(g)) => {
                        let op = input
                            .as_slice()
                            .iter()
                            .find_map(|t| match t {
                                TokenTree::Punct(p) if matches!(p.as_char(), '*' | '+' | '?') => {
                                    Some(p.as_char())
                                }
                                _ => None,
                            })
                            .context("missing matcher repetition operator")?;
                        self.path.push(MatcherGroup {
                            id: self.next_group,
                            op,
                        });
                        self.next_group += 1;
                        // Unlike actual delimiters, a repetition has no boundary
                        // in the input. Only a trailing optional group can
                        // consume the rest of its enclosing input.
                        let trailing = can_take_rest
                            && matches!(input.as_slice(), [TokenTree::Punct(p)] if p.as_char() == '?');
                        let body = self.lower(g.stream(), trailing)?;
                        self.path.pop();
                        pattern.extend([
                            TokenTree::Punct(dollar),
                            TokenTree::Group(Group::new(g.delimiter(), body)),
                        ]);
                    }
                    _ => anyhow::bail!("invalid matcher capture"),
                },
                TokenTree::Group(g) => {
                    let body = self.lower(g.stream(), true)?;
                    pattern.extend([TokenTree::Group(Group::new(g.delimiter(), body))]);
                }
                other => pattern.extend([other]),
            }
        }
        Ok(pattern)
    }
}

#[derive(Debug)]
pub(super) struct CapturePattern {
    pub(super) literal: Option<String>,
    matcher: ExpanderMatcher,
    pub(super) fields: Fields,
}

impl CapturePattern {
    pub(super) fn parse(input: ParseStream<'_>, context: RuleContext<'_>) -> syn::Result<Self> {
        Self::compile(
            context.pattern(group(input, Delimiter::Parenthesis)?)?,
            context.span,
        )
        .map_err(|e| input.error(e))
    }

    pub(super) fn bind(&self, scope: &mut Scope) {
        scope.bind_pattern(self.fields.clone());
    }

    pub(super) fn compile(pattern: TokenStream, span: Span) -> Result<Self> {
        Matcher::parse(pattern)?.compile(span)
    }

    pub(super) fn captures(
        &self,
        tokens: &TopSubtree,
        doc: &Document<'_>,
    ) -> Result<Option<Captures>> {
        self.matcher
            .captures(tokens, doc.call.site, &doc.call.work)?
            .map(|matched| self.bindings(&matched))
            .transpose()
    }

    pub(super) fn match_prefix<'a>(
        &'a self,
        input: &mut MatcherInput<'a>,
        separator: char,
        doc: &'a Document<'_>,
    ) -> Result<Option<Captures>> {
        self.matcher
            .match_prefix(input, separator, doc.call.site, &doc.call.work)?
            .map(|matched| self.bindings(&matched))
            .transpose()
    }

    fn bindings(&self, matched: &ExpanderCaptures<'_>) -> Result<Captures> {
        self.fields
            .iter()
            .map(|(name, path)| {
                let value = Self::value(matched.get(name)?, path.len())?;
                Ok((name.clone(), value))
            })
            .collect()
    }

    fn value(capture: ExpanderCapture<'_>, depth: usize) -> Result<Value> {
        // Stop at the depth written in the rule. For `:tokens` the matcher
        // has one extra repetition whose fragments form a single value.
        if depth == 0 {
            return Ok(Value::from(capture.tokens()?));
        }
        let items = capture
            .repetitions()?
            .map(|item| Self::value(item, depth - 1))
            .collect::<Result<Vec<_>>>()?;
        Ok(Value::Repeated(items.into()))
    }
}
