//! Output templates for structured arms. The same substitution syntax can build
//! generated Rust or describe a captured token in a `reads` clause.

use std::{mem, rc::Rc};

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter as ProcDelimiter, TokenStream, TokenTree};
use rg_tt::{
    Span, TopSubtree,
    tt::{
        Delimiter, DelimiterKind, Ident, Leaf, LitKind, Literal, MAX_GLUED_PUNCT_LEN,
        TopSubtreeBuilder,
    },
};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
};

use super::{
    Bindings, Document, Value,
    block::Block,
    name::Name,
    projection::Projection,
    scope::{Driver, Scope},
};
use crate::{
    descriptions::DescriptionNames,
    language::{RuleContext, RuleLocation, word},
    reads::ParsedReads,
    tokens,
};

/// A Rust repetition follows the captures from one matcher group. A
/// structured block inside the repetition sees only the current iteration.
#[derive(Debug)]
struct Repeat {
    body: Template,
    separator: TopSubtree,
    op: char,
    captures: Vec<Driver>,
}

impl Repeat {
    fn parse(
        body: TokenStream,
        input: &mut impl Iterator<Item = TokenTree>,
        context: RuleContext<'_>,
        reads: Option<&DescriptionNames>,
    ) -> Result<Self> {
        let span = context.span;
        let mut separator = Vec::new();
        let op = loop {
            let token = input.next().context("missing repetition operator")?;
            if let TokenTree::Punct(p) = &token
                && matches!(p.as_char(), '*' | '+' | '?')
            {
                break p.as_char();
            }
            // Rust tokenizes a separator such as `::` into several
            // punctuation marks and a lifetime into a quote and a name.
            let valid = match (&token, separator.as_slice()) {
                (TokenTree::Group(_), _) => false,
                (_, []) => true,
                (TokenTree::Ident(_), [TokenTree::Punct(p)]) => p.as_char() == '\'',
                (TokenTree::Punct(_), previous) => {
                    previous.len() < MAX_GLUED_PUNCT_LEN
                        && previous.iter().all(|t| matches!(t, TokenTree::Punct(_)))
                }
                _ => false,
            };
            anyhow::ensure!(valid, "expected a repetition operator");
            separator.push(token);
        };
        anyhow::ensure!(
            op != '?' || separator.is_empty(),
            "optional repetition cannot have a separator"
        );
        Ok(Self {
            body: Template::parse(body, context, reads)?,
            separator: tokens::token_tree(separator.into_iter().collect(), span)?,
            op,
            captures: Vec::new(),
        })
    }

    fn append(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        output: &mut TopSubtreeBuilder,
        mode: RenderMode,
    ) -> Result<bool> {
        let mut columns = Vec::new();
        for driver in &self.captures {
            let mut value = bindings.values.get(&driver.root);
            if let Some(field) = &driver.field {
                value = match value {
                    Some(Value::Record(record)) => record.get(field),
                    _ => None,
                };
            }
            let Some(Value::Repeated(values)) = value else {
                anyhow::bail!("missing repeated capture {}", driver.root);
            };
            columns.push((driver, values));
        }
        let len = columns[0].1.len();
        anyhow::ensure!(
            columns.iter().all(|(_, values)| values.len() == len),
            "different repetition lengths"
        );
        for i in 0..len {
            let mut row = bindings.fork(doc)?;
            row.indices.push(i);
            for (driver, values) in &columns {
                if let Some(field) = &driver.field {
                    let Some(Value::Record(record)) = row.values.get_mut(&driver.root) else {
                        unreachable!("checked record driver")
                    };
                    Rc::make_mut(record).insert(field.clone(), values[i].clone());
                } else {
                    row.values.insert(driver.root.clone(), values[i].clone());
                }
            }
            if i > 0 {
                doc.call.append(output, &self.separator)?;
            }
            if !self.body.append(doc, &row, output, mode)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[derive(Debug)]
enum Part {
    Literal(TopSubtree),
    Group(DelimiterKind, Template, Span),
    Variable(Projection),
    Projection(Projection),
    Block(Box<Block>),
    Repeat(Repeat),
    Name(Box<Name>, Span),
    Index(usize, Span, RuleLocation),
    Count(String, usize, Span, RuleLocation),
    Ignore(String, RuleLocation),
    DollarCrate(Span),
    // A read is atomic. An unfinished payload must not leave a dangling
    // `expr(` or swallow the next complete statement.
    Read(String, Template, Span),
}

impl Part {
    fn substitution(
        stream: TokenStream,
        context: RuleContext<'_>,
        reads: Option<&DescriptionNames>,
    ) -> Result<Self> {
        let span = context.span;
        let mut tokens = stream.clone().into_iter();
        let first = tokens.next().context("empty substitution")?.to_string();
        let call = matches!(tokens.next(), Some(TokenTree::Group(_)));
        match first.as_str() {
            "for" | "let" | "when" | "match" => {
                Ok(Self::Block(Box::new(Block::parse(stream, context, reads)?)))
            }
            "concat" | "snake_case" | "upper_camel_case" if call => {
                Ok(Self::Name(Box::new(Name::parse(stream, context)?), span))
            }
            "ignore" | "index" | "count" if call => Ok((|input: ParseStream| {
                let at = RuleLocation::new(input.span());
                let op = word(input)?;
                let args;
                syn::parenthesized!(args in input);
                let name = if op != "index" {
                    args.parse::<Token![$]>()?;
                    word(&args)?
                } else {
                    String::new()
                };
                let depth = if args.is_empty() {
                    0
                } else {
                    if op == "count" {
                        args.parse::<Token![,]>()?;
                    }
                    if op == "ignore" {
                        return Err(args.error("expected one capture"));
                    }
                    args.parse::<syn::LitInt>()?.base10_parse()?
                };
                if !args.is_empty() {
                    return Err(args.error("unexpected repetition argument"));
                }
                Ok(match op.as_str() {
                    "index" => Self::Index(depth, span, at),
                    "count" => Self::Count(name, depth, span, at),
                    _ => Self::Ignore(name, at),
                })
            })
            .parse2(stream)?),
            "len" if call => anyhow::bail!("use count on a repeated capture"),
            _ => Ok(Self::Projection(Projection::parse_stream(stream, context)?)),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RenderMode {
    Tokens,
    Reads,
}

/// Literal Rust and substitutions. Parse a read payload as an ordinary
/// template, even when its surrounding loop can emit partial reads.
#[derive(Debug)]
pub(super) struct Template(Box<[Part]>);

impl Template {
    pub(super) fn compile(stream: TokenStream, context: RuleContext<'_>) -> Result<Self> {
        Self::parse(stream, context, None)
    }

    pub(super) fn parse(
        stream: TokenStream,
        context: RuleContext<'_>,
        reads: Option<&DescriptionNames>,
    ) -> Result<Self> {
        let span = context.span;
        let mut parts = Vec::new();
        let mut literal = TokenStream::new();
        let mut input = stream.into_iter();
        while let Some(token) = input.next() {
            let part = match token {
                TokenTree::Punct(p) if p.as_char() == '$' => match input.next() {
                    Some(TokenTree::Ident(name)) if name == "crate" => Part::DollarCrate(span),
                    Some(TokenTree::Ident(name)) => {
                        if let Some(value) = context.parameter(&name) {
                            literal.extend([TokenTree::Ident(value)]);
                            continue;
                        }
                        Part::Variable(Projection::binding(name))
                    }
                    Some(TokenTree::Group(g)) if g.delimiter() == ProcDelimiter::Brace => {
                        Part::substitution(g.stream(), context, reads)?
                    }
                    Some(TokenTree::Group(g)) if g.delimiter() == ProcDelimiter::Parenthesis => {
                        Part::Repeat(Repeat::parse(g.stream(), &mut input, context, reads)?)
                    }
                    Some(TokenTree::Punct(dollar)) if dollar.as_char() == '$' => {
                        literal.extend([TokenTree::Punct(dollar)]);
                        continue;
                    }
                    _ => anyhow::bail!("expected a capture or a substitution"),
                },
                TokenTree::Ident(role) if reads.is_some() => {
                    let at = RuleLocation::new(role.span());
                    let Some(TokenTree::Group(group)) = input.next() else {
                        return Err(anyhow::anyhow!("expected arguments for {role}").context(at));
                    };
                    if group.delimiter() != ProcDelimiter::Parenthesis
                        || !matches!(input.next(), Some(TokenTree::Punct(p)) if p.as_char() == ';')
                    {
                        return Err(
                            anyhow::anyhow!("expected {role}(...) followed by ';'").context(at)
                        );
                    }
                    ParsedReads::check(
                        &role.to_string(),
                        context.read_arguments(group.stream())?,
                        reads.expect("read template"),
                        span,
                    )
                    .context(at)?;
                    Part::Read(
                        role.to_string(),
                        Self::compile(group.stream(), context)?,
                        span,
                    )
                }
                TokenTree::Group(g) => Part::Group(
                    tokens::delimiter_kind(g.delimiter()),
                    Self::compile(g.stream(), context)?,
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
        Ok(Self(parts.into_boxed_slice()))
    }

    pub(super) fn literal(&self) -> bool {
        matches!(&*self.0, [Part::Literal(_)])
    }

    pub(super) fn direct(&self) -> bool {
        self.0.iter().all(|part| match part {
            Part::Literal(_) | Part::Variable(_) | Part::DollarCrate(_) => true,
            Part::Group(_, body, _) | Part::Read(_, body, _) => body.direct(),
            Part::Repeat(repeat) => repeat.body.direct(),
            _ => false,
        })
    }

    pub(super) fn check(&mut self, scope: &mut Scope) -> Result<()> {
        for part in &mut self.0 {
            match part {
                Part::Variable(path) | Part::Projection(path) => {
                    path.check(scope)?.require_tokens()?
                }
                Part::Read(_, template, _) | Part::Group(_, template, _) => {
                    template.check(scope)?
                }
                Part::Block(block) => block.check(scope)?,
                Part::Repeat(repeat) => {
                    repeat.captures = scope.repeat(repeat.op, |scope| repeat.body.check(scope))?;
                }
                Part::Index(depth, _, at) => scope.index(*depth).context(*at)?,
                Part::Count(name, depth, _, at) => scope
                    .resolve(name, Some(*depth))
                    .context(*at)?
                    .require_tokens()?,
                Part::Ignore(name, at) => {
                    scope.resolve(name, None).context(*at)?.require_tokens()?
                }
                Part::Name(name, _) => name.check(scope)?,
                Part::Literal(_) | Part::DollarCrate(_) => {}
            }
        }
        Ok(())
    }

    pub(super) fn render(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        mode: RenderMode,
    ) -> Result<Option<TopSubtree>> {
        let mut output = TopSubtreeBuilder::new(Delimiter::invisible_spanned(doc.call.site));
        Ok(self
            .append(doc, bindings, &mut output, mode)?
            .then(|| output.build()))
    }

    /// False means an input was incomplete. Discard the enclosing template
    /// before exposing any of the Rust tokens it has already emitted.
    fn append(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        output: &mut TopSubtreeBuilder,
        mode: RenderMode,
    ) -> Result<bool> {
        for part in &self.0 {
            doc.call.spend(1)?;
            match part {
                Part::Literal(tokens) => doc.call.append(output, tokens)?,
                Part::Variable(path) | Part::Projection(path) => {
                    let Some(tokens) = path.get(doc, bindings)?.tokens(doc)? else {
                        return Ok(false);
                    };
                    doc.call.append(output, &tokens)?;
                }
                Part::Group(kind, template, span) => {
                    output.open(*kind, *span);
                    if !template.append(doc, bindings, output, RenderMode::Tokens)? {
                        return Ok(false);
                    }
                    output.close(*span);
                }
                Part::Read(name, payload, span) => {
                    let Some(tokens) = payload.render(doc, bindings, RenderMode::Tokens)? else {
                        continue;
                    };
                    output.push(Leaf::Ident(Ident::new(name, *span)));
                    output.open(DelimiterKind::Parenthesis, *span);
                    doc.call.append(output, &tokens)?;
                    output.close(*span);
                    output.push(Leaf::Punct(rg_tt::tt::Punct {
                        char: ';',
                        spacing: rg_tt::tt::Spacing::Alone,
                        span: *span,
                    }));
                }
                Part::Repeat(repeat) => {
                    if !repeat.append(doc, bindings, output, mode)? {
                        return Ok(false);
                    }
                }
                Part::Block(block) => {
                    if !block.append(doc, bindings, output, mode)? {
                        return Ok(false);
                    }
                }
                Part::DollarCrate(span) => {
                    let mut span = *span;
                    if let Some((package, target)) = doc.call.defining_crate {
                        span.bind_dollar_crate(package, target);
                    }
                    output.push(Leaf::Ident(Ident::new("$crate", span)));
                }
                Part::Name(name, span) => {
                    let Some(ident) = name.render(doc, bindings, *span)? else {
                        return Ok(false);
                    };
                    output.push(Leaf::Ident(ident));
                }
                Part::Index(depth, span, _) | Part::Count(_, depth, span, _) => {
                    let number = if let Part::Count(name, ..) = part {
                        bindings.values[name].count(*depth, doc)?
                    } else {
                        let indices = &bindings.indices;
                        indices[indices.len() - 1 - depth]
                    };
                    output.push(Leaf::Literal(Literal::new(
                        &number.to_string(),
                        *span,
                        LitKind::Integer,
                        "",
                    )));
                }
                Part::Ignore(..) => {}
            }
        }
        Ok(true)
    }
}
