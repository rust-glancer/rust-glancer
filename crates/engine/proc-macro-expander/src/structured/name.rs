//! Generated identifiers use the same spelling and origin rules in every arm.

use anyhow::{Context as _, Result};
use heck::{ToSnakeCase as _, ToUpperCamelCase as _};
use proc_macro2::{TokenStream, TokenTree};
use rg_std::ExpectedUnique;
use rg_syntax::{LexedStr, SyntaxKind};
use rg_tt::{
    Span,
    tt::{Ident, Leaf, LitKind, TtElement},
};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
};

use super::{
    Bindings, Document,
    projection::Projection,
    scope::Scope,
    template::{RenderMode, Template},
};
use crate::language::{RuleContext, word};

#[derive(Debug)]
pub(super) enum Name {
    Concat(Vec<Template>),
    Snake(Projection),
    UpperCamel(Projection),
}

impl Name {
    pub(super) fn parse(stream: TokenStream, context: RuleContext<'_>) -> Result<Self> {
        Ok((|input: ParseStream| {
            let op = word(input)?;
            let args;
            syn::parenthesized!(args in input);
            if op != "concat" {
                let path = Projection::parse(&args, context)?;
                if !args.is_empty() {
                    return Err(args.error("expected one identifier path"));
                }
                return Ok(if op == "snake_case" {
                    Self::Snake(path)
                } else {
                    Self::UpperCamel(path)
                });
            }
            let mut pieces = Vec::new();
            while !args.is_empty() {
                let mut part = TokenStream::new();
                while !args.is_empty() && !args.peek(Token![,]) {
                    part.extend([args.parse::<TokenTree>()?]);
                }
                if part.is_empty() {
                    return Err(args.error("expected a concat argument"));
                }
                pieces.push(Template::compile(part, context).map_err(|e| args.error(e))?);
                if !args.is_empty() {
                    args.parse::<Token![,]>()?;
                }
            }
            if pieces.len() < 2 {
                return Err(input.error("concat needs at least two arguments"));
            }
            Ok(Self::Concat(pieces))
        })
        .parse2(stream)?)
    }

    pub(super) fn check(&mut self, scope: &mut Scope) -> Result<()> {
        match self {
            Self::Concat(parts) => {
                for part in parts {
                    part.check(scope)?;
                }
            }
            Self::Snake(path) | Self::UpperCamel(path) => path.check(scope)?.require_tokens()?,
        }
        Ok(())
    }

    pub(super) fn render(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        span: Span,
    ) -> Result<Option<Ident>> {
        let (name, origin) = match self {
            Self::Concat(parts) => {
                let mut name = String::new();
                let mut dynamic = ExpectedUnique::new();
                for (index, part) in parts.iter().enumerate() {
                    let Some(tokens) = part.render(doc, bindings, RenderMode::Tokens)? else {
                        return Ok(None);
                    };
                    let mut it = tokens.iter();
                    let first = it.next();
                    let (text, source) = match &first {
                        Some(TtElement::Leaf(Leaf::Ident(id))) => (id.sym.as_str(), id.span),
                        Some(TtElement::Leaf(Leaf::Literal(lit))) if lit.suffix().is_empty() => {
                            let valid = match lit.kind {
                                LitKind::Str => !lit.text().contains('\\'),
                                LitKind::StrRaw(_) => true,
                                LitKind::Integer => {
                                    lit.text().bytes().all(|c| c.is_ascii_digit() || c == b'_')
                                }
                                _ => false,
                            };
                            anyhow::ensure!(valid, "expected string or decimal integer in concat");
                            (lit.text(), lit.span)
                        }
                        _ => anyhow::bail!("expected an identifier or literal in concat"),
                    };
                    anyhow::ensure!(it.is_empty(), "expected a single token per concat argument");
                    // Count computed pieces even when a conversion has
                    // dropped its input span, as in `Order_order`.
                    if !part.literal() {
                        dynamic.push((index, source));
                    }
                    doc.call.spend(text.len())?;
                    name.push_str(text);
                }
                // A fixed prefix or suffix can follow an earlier one.
                // `OrderBuilderError` still points to `Order`.
                let origin = match dynamic.into_option() {
                    Some((i, source)) if i == 0 || i + 1 == parts.len() => source,
                    _ => span,
                };
                (name, origin)
            }
            Self::Snake(path) | Self::UpperCamel(path) => {
                let Some(tokens) = path.get(doc, bindings)?.tokens(doc)? else {
                    return Ok(None);
                };
                let mut it = tokens.iter();
                let ident = it.expect_ident().ok().context("expected one identifier")?;
                anyhow::ensure!(it.is_empty(), "expected one identifier");
                doc.call.spend(ident.sym.as_str().len())?;
                let converted = match self {
                    Self::Snake(_) => ident.sym.as_str().to_snake_case(),
                    _ => ident.sym.as_str().to_upper_camel_case(),
                };
                doc.call.spend(converted.len())?;
                (converted, span)
            }
        };
        Self::identifier(&name, span, origin).map(Some)
    }

    pub(super) fn identifier(name: &str, span: Span, origin: Span) -> Result<Ident> {
        let edition = span.ctx.edition();
        let raw =
            SyntaxKind::from_keyword(name, edition).is_some_and(|k| k.is_strict_keyword(edition));
        let spelling = if raw { &format!("r#{name}") } else { name };
        let lexed = LexedStr::new(edition, spelling);
        anyhow::ensure!(
            lexed.len() == 1
                && lexed.kind(0) == SyntaxKind::IDENT
                && lexed.error(0).is_none()
                && !matches!(
                    spelling,
                    "r#self" | "r#Self" | "r#super" | "r#crate" | "_" | "r#_"
                ),
            "invalid generated identifier"
        );
        Ok(Ident::new(spelling, origin))
    }
}
