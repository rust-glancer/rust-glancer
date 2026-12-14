//! Ask the Rust matcher to transcribe one group per capture. Repeated
//! captures get one more group per iteration, including empty iterations.
//! For example, `get(x, y); clear()` can give `{{get}{clear}} {{{x}{y}}{}}`.

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter, Group, Ident, TokenStream, TokenTree};
use quote::quote;
use rg_macro_expand::ExpanderRule;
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

#[derive(Debug)]
struct Capture {
    name: String,
    path: Vec<MatcherGroup>,
}

impl Capture {
    fn fields(captures: &[Self]) -> Fields {
        captures
            .iter()
            .map(|c| (c.name.clone(), c.path.clone()))
            .collect()
    }

    fn value(group: TopSubtree, depth: usize) -> Result<Value> {
        if depth == 0 {
            return Ok(Value::from(group));
        }
        let mut groups = group.iter();
        let mut values = Vec::new();
        while !groups.is_empty() {
            values.push(Self::value(tokens::take_group(&mut groups)?, depth - 1)?);
        }
        Ok(Value::Repeated(values.into()))
    }
}

#[derive(Default)]
pub(super) struct Matcher {
    pub(super) pattern: TokenStream,
    captures: Vec<Capture>,
    template: TokenStream,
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

    /// Entry patterns cannot consume the comma boundary. Add a private
    /// optional tail to return the unconsumed part of the input.
    pub(super) fn entry(tokens: TokenStream, span: Span) -> Result<(CapturePattern, String)> {
        let mut matcher = Self::default();
        matcher.pattern = matcher.lower(tokens, false)?;
        let mut name = String::from("__rg_tail");
        while matcher.captures.iter().any(|c| c.name == name) {
            name.push('_');
        }
        let tail = quote::format_ident!("{name}");
        let rest = matcher.lower(quote!($(, $ #tail:tokens)?), true)?;
        matcher.pattern.extend(rest);
        Ok((matcher.compile(span)?, name))
    }

    pub(super) fn fields(&self) -> Fields {
        Capture::fields(&self.captures)
    }

    pub(super) fn compile(self, span: Span) -> Result<CapturePattern> {
        let mut input = self.pattern.clone().into_iter();
        let literal = match (input.next(), input.next()) {
            (Some(TokenTree::Ident(id)), None) => Some(id.to_string()),
            _ => None,
        };
        let rule = ExpanderRule::compile(
            &tokens::token_tree(self.pattern, span)?,
            &tokens::token_tree(self.template, span)?,
        )?;
        Ok(CapturePattern {
            literal,
            rule,
            captures: self.captures,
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
                        let at = RuleLocation::new(name.span());
                        self.capture(name, tail).context(at)?;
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

    fn capture(&mut self, name: Ident, tail: bool) -> Result<()> {
        anyhow::ensure!(
            !self.captures.iter().any(|c| name == c.name.as_str()),
            "duplicate matcher capture {name}"
        );
        let mut captured = if tail {
            quote!($( $ #name )*)
        } else {
            quote!($ #name)
        };
        for _ in &self.path {
            captured = quote!($( { #captured } )*);
        }
        self.template.extend(quote!({#captured}));
        self.captures.push(Capture {
            name: name.to_string(),
            path: self.path.clone(),
        });
        Ok(())
    }
}

#[derive(Debug)]
pub(super) struct CapturePattern {
    pub(super) literal: Option<String>,
    rule: ExpanderRule,
    captures: Vec<Capture>,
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
        scope.bind_pattern(self.fields());
    }

    pub(super) fn fields(&self) -> Fields {
        Capture::fields(&self.captures)
    }

    pub(super) fn compile(pattern: TokenStream, span: Span) -> Result<Self> {
        Matcher::parse(pattern)?.compile(span)
    }

    pub(super) fn captures(
        &self,
        tokens: &TopSubtree,
        doc: &Document<'_>,
    ) -> Result<Option<Captures>> {
        let Some(result) = self.rule.expand(tokens, doc.call.site, &doc.call.work)? else {
            return Ok(None);
        };
        let mut groups = result.iter();
        let mut bindings = Captures::new();
        for capture in &self.captures {
            let group = tokens::take_group(&mut groups)?;
            bindings.insert(
                capture.name.clone(),
                Capture::value(group, capture.path.len())?,
            );
        }
        Ok(Some(bindings))
    }
}
