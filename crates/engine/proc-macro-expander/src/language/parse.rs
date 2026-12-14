//! A rule has one result and optional reads. Attribute choices use the
//! same result grammar as unconditional attributes.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use rg_ir_model::ProcMacroKind;
use syn::{
    Ident, Token,
    ext::IdentExt as _,
    parse::{Parse, ParseStream},
    token::{Brace, Paren},
};

use super::{ArmOutputKind, RuleContext};
use crate::{AttributeEffect, structured::StructuredOutput};

mod kw {
    syn::custom_keyword!(attr);
    syn::custom_keyword!(derive);
    syn::custom_keyword!(reads);
    syn::custom_keyword!(keep);
    syn::custom_keyword!(remove);
    syn::custom_keyword!(unknown);
    syn::custom_keyword!(opaque);
}

pub(super) enum ParsedOutput {
    Template(ArmOutputKind, TokenStream),
    Conditional(StructuredOutput),
}

pub(super) struct ParsedArm {
    pub(super) style: ProcMacroKind,
    pub(super) arguments: Option<TokenStream>,
    pub(super) pattern: TokenStream,
    pub(super) output: ParsedOutput,
    pub(super) reads: TokenStream,
}

impl ParsedArm {
    pub(super) fn parse(input: ParseStream<'_>, context: RuleContext<'_>) -> syn::Result<Self> {
        let lookahead = input.lookahead1();
        let style = if lookahead.peek(Paren) {
            ProcMacroKind::FunctionLike
        } else if lookahead.peek(kw::attr) {
            input.parse::<kw::attr>()?;
            ProcMacroKind::Attribute
        } else if lookahead.peek(kw::derive) {
            input.parse::<kw::derive>()?;
            ProcMacroKind::Derive
        } else {
            return Err(lookahead.error());
        };

        let first = context.pattern(group(input, Delimiter::Parenthesis)?)?;
        let (arguments, pattern) = match style {
            ProcMacroKind::FunctionLike => (None, first),
            ProcMacroKind::Attribute => (
                Some(first),
                context.pattern(group(input, Delimiter::Parenthesis)?)?,
            ),
            ProcMacroKind::Derive => {
                if !first.is_empty() {
                    return Err(input.error("derive takes no arguments"));
                }
                (
                    None,
                    context.pattern(group(input, Delimiter::Parenthesis)?)?,
                )
            }
        };

        input.parse::<Token![=>]>()?;
        let output = if style == ProcMacroKind::Attribute && input.peek(Token![match]) {
            ParsedOutput::Conditional(StructuredOutput::parse(
                input,
                context,
                Self::attribute_output,
            )?)
        } else if style == ProcMacroKind::Attribute {
            let (effect, tokens) = Self::attribute_output(input)?;
            ParsedOutput::Template(ArmOutputKind::Attribute(effect), tokens)
        } else if input.peek(Brace) {
            ParsedOutput::Template(ArmOutputKind::Rust, group(input, Delimiter::Brace)?)
        } else if style == ProcMacroKind::FunctionLike && input.peek(kw::unknown) {
            input.parse::<kw::unknown>()?;
            ParsedOutput::Template(ArmOutputKind::Unknown, TokenStream::new())
        } else if style == ProcMacroKind::FunctionLike && input.peek(kw::opaque) {
            input.parse::<kw::opaque>()?;
            let ty = group(input, Delimiter::Parenthesis)?;
            if ty.is_empty() {
                return Err(input.error("opaque output needs a type"));
            }
            ParsedOutput::Template(ArmOutputKind::Opaque, ty)
        } else {
            return Err(input.error("expected an output template"));
        };
        let reads = if input.peek(kw::reads) {
            input.parse::<kw::reads>()?;
            group(input, Delimiter::Brace)?
        } else {
            TokenStream::new()
        };
        input.parse::<Token![;]>()?;

        Ok(Self {
            style,
            arguments,
            pattern,
            output,
            reads,
        })
    }

    /// A result can appear after the arm matcher or in a branch of a match.
    fn attribute_output(input: ParseStream<'_>) -> syn::Result<(AttributeEffect, TokenStream)> {
        if input.peek(kw::keep) {
            input.parse::<kw::keep>()?;
            let siblings = if input.peek(Brace) {
                group(input, Delimiter::Brace)?
            } else {
                TokenStream::new()
            };
            Ok((AttributeEffect::Keep, siblings))
        } else if input.peek(kw::remove) {
            input.parse::<kw::remove>()?;
            Ok((AttributeEffect::Remove, TokenStream::new()))
        } else if input.peek(Brace) {
            let tokens = group(input, Delimiter::Brace)?;
            if tokens.is_empty() {
                return Err(input.error("use remove for an empty attribute replacement"));
            }
            Ok((AttributeEffect::Replace, tokens))
        } else {
            Err(input.error("expected an output template, keep or remove"))
        }
    }
}

/// A pattern that captures the whole input with one fragment, such as `$f:item`.
pub(super) struct SingleCapture {
    pub(super) name: String,
    pub(super) fragment: String,
}

impl Parse for SingleCapture {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        input.parse::<Token![$]>()?;
        let name = word(input)?;
        input.parse::<Token![:]>()?;
        Ok(Self {
            name,
            fragment: word(input)?,
        })
    }
}

pub(crate) fn word(input: ParseStream<'_>) -> syn::Result<String> {
    input.call(Ident::parse_any).map(|ident| ident.to_string())
}

pub(crate) fn group(input: ParseStream<'_>, delimiter: Delimiter) -> syn::Result<TokenStream> {
    match input.parse::<TokenTree>()? {
        TokenTree::Group(group) if group.delimiter() == delimiter => Ok(group.stream()),
        _ => Err(input.error("unexpected delimiter")),
    }
}
