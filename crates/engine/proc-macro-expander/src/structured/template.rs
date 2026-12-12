//! Output templates for structured arms. The same substitution syntax can build
//! generated Rust or describe a captured token in a `reads` clause.

use std::mem;

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter as ProcDelimiter, TokenStream, TokenTree};
use rg_std::ExpectedUnique;
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, DelimiterKind, Ident, Leaf, TopSubtreeBuilder},
};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
};

use super::{Bindings, block::Block, projection::Projection, view::Document};
use crate::{language::word, tokens};

#[derive(Debug)]
enum Part {
    Literal(TopSubtree),
    Group(DelimiterKind, Template, Span),
    Projection(Projection),
    Block(Block),
    Concat(Vec<Template>, Span),
    DollarCrate(Span),
}

impl Part {
    fn substitution(stream: TokenStream, span: Span) -> Result<Self> {
        let first = stream
            .clone()
            .into_iter()
            .next()
            .context("empty substitution")?
            .to_string();
        match first.as_str() {
            "for" | "let" | "when" => Ok(Self::Block(Block::parse(stream, span)?)),
            "concat" => {
                let args = (|input: ParseStream| {
                    word(input)?;
                    let pieces;
                    syn::parenthesized!(pieces in input);
                    let mut args = Vec::new();
                    while !pieces.is_empty() {
                        let mut part = TokenStream::new();
                        while !pieces.is_empty() && !pieces.peek(Token![,]) {
                            part.extend([pieces.parse::<TokenTree>()?]);
                        }
                        if part.is_empty() {
                            return Err(pieces.error("expected a concat argument"));
                        }
                        args.push(Template::compile(part, span).map_err(|e| pieces.error(e))?);
                        if !pieces.is_empty() {
                            pieces.parse::<Token![,]>()?;
                        }
                    }
                    if args.len() < 2 {
                        return Err(input.error("concat needs at least two arguments"));
                    }
                    Ok(args)
                })
                .parse2(stream)?;
                Ok(Self::Concat(args, span))
            }
            _ => Ok(Self::Projection(Projection::parse_stream(stream, span)?)),
        }
    }
}

/// Whether a block must produce its full token sequence or may emit the individual
/// reads it could establish from a partially understood input.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderMode {
    Tokens,
    Reads,
}

/// A sequence of literal tokens and substitutions. In `fn ${f.name}() {}` the
/// function name comes from the matched field and keeps its source location.
/// The surrounding tokens come from the rule.
#[derive(Debug)]
pub(super) struct Template(Vec<Part>);

impl Template {
    pub(super) fn compile(stream: TokenStream, span: Span) -> Result<Self> {
        let mut parts = Vec::new();
        let mut literal = TokenStream::new();
        let mut input = stream.into_iter();
        while let Some(token) = input.next() {
            let part = match token {
                TokenTree::Punct(p) if p.as_char() == '$' => match input.next() {
                    Some(TokenTree::Ident(name)) if name == "crate" => Part::DollarCrate(span),
                    Some(TokenTree::Ident(name)) => {
                        Part::Projection(Projection::binding(name.to_string()))
                    }
                    Some(TokenTree::Group(g)) if g.delimiter() == ProcDelimiter::Brace => {
                        Part::substitution(g.stream(), span)?
                    }
                    _ => anyhow::bail!("expected a capture or a structured substitution"),
                },
                TokenTree::Group(g) => Part::Group(
                    tokens::delimiter_kind(g.delimiter()),
                    Self::compile(g.stream(), span)?,
                    span,
                ),
                other => {
                    literal.extend([other]);
                    continue;
                }
            };
            if !literal.is_empty() {
                parts.push(Part::Literal(tokens::token_tree(
                    mem::take(&mut literal),
                    span,
                )?));
            }
            parts.push(part);
        }
        if !literal.is_empty() {
            parts.push(Part::Literal(tokens::token_tree(literal, span)?));
        }
        Ok(Self(parts))
    }

    pub(super) fn render(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        mode: RenderMode,
    ) -> Result<TopSubtree> {
        let mut output = TopSubtreeBuilder::new(Delimiter::invisible_spanned(doc.site));
        self.append(doc, bindings, &mut output, mode)?;
        Ok(output.build())
    }

    fn append(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        output: &mut TopSubtreeBuilder,
        mode: RenderMode,
    ) -> Result<()> {
        for part in &self.0 {
            doc.spend(1)?;
            match part {
                Part::Literal(tokens) => doc.append(output, tokens)?,
                Part::Projection(path) => {
                    doc.append(output, &path.get(doc, bindings)?.tokens(doc)?)?
                }
                Part::Group(kind, template, span) => {
                    output.open(*kind, *span);
                    // A reads block can emit some of its reads. Inside any one
                    // `expr(...)`, though, dropping a piece could change the expression.
                    template.append(doc, bindings, output, RenderMode::Tokens)?;
                    output.close(*span);
                }
                Part::Block(block) => block.append(doc, bindings, output, mode)?,
                Part::DollarCrate(span) => {
                    let mut span = *span;
                    if let Some((package, target)) = doc.defining_crate {
                        span.bind_dollar_crate(package, target);
                    }
                    output.push(Leaf::Ident(Ident::new("$crate", span)));
                }
                Part::Concat(parts, span) => {
                    let mut name = String::new();
                    // In concat(${s.name}, Builder) the type name is the only
                    // input. Keep its origin so tools can relate OrderBuilder
                    // to Order. A join of two inputs has no single origin.
                    let mut inputs = ExpectedUnique::new();
                    for (index, part) in parts.iter().enumerate() {
                        let tokens = part.render(doc, bindings, RenderMode::Tokens)?;
                        let mut it = tokens.iter();
                        let ident = it
                            .expect_ident()
                            .ok()
                            .context("concat expects identifier pieces")?;
                        anyhow::ensure!(
                            it.is_empty(),
                            "concat expects a single identifier per piece"
                        );
                        if ident.span != *span {
                            inputs.push((index, ident.span));
                        }
                        name.push_str(ident.sym.as_str());
                    }
                    syn::parse_str::<syn::Ident>(&name).context("invalid joined identifier")?;
                    let origin = match inputs.into_option() {
                        Some((i, input)) if i == 0 || i + 1 == parts.len() => input,
                        _ => *span,
                    };
                    output.push(Leaf::Ident(Ident::new(&name, origin)));
                }
            }
        }
        Ok(())
    }
}
