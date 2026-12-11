//! Read one arm of a `.rge` file, leaving Rust patterns and templates as tokens
//! for the compiler. For example, `attr(skip($p:ident)) ($f:item)` has an
//! argument pattern and a separate pattern for the annotated function.

use proc_macro2::{Delimiter, TokenStream, TokenTree};
use rg_ir_model::ProcMacroKind;
use syn::{
    Ident, Token,
    ext::IdentExt as _,
    parse::{Parse, ParseStream},
    token::{Brace, Paren},
};

use crate::ExpanderResult;

mod kw {
    syn::custom_keyword!(attr);
    syn::custom_keyword!(derive);
    syn::custom_keyword!(reads);
    syn::custom_keyword!(unknown);
    syn::custom_keyword!(opaque);
}

pub(super) struct ParsedArm {
    pub(super) style: ProcMacroKind,
    pub(super) arguments: Option<TokenStream>,
    pub(super) pattern: TokenStream,
    pub(super) output: ExpanderResult<TokenStream>,
    pub(super) reads: TokenStream,
}

impl Parse for ParsedArm {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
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

        let first = group(input, Delimiter::Parenthesis)?;
        let (arguments, pattern) = match style {
            ProcMacroKind::FunctionLike => (None, first),
            ProcMacroKind::Attribute => (Some(first), group(input, Delimiter::Parenthesis)?),
            ProcMacroKind::Derive => {
                if !first.is_empty() {
                    return Err(input.error("derive takes no arguments"));
                }
                (None, group(input, Delimiter::Parenthesis)?)
            }
        };

        input.parse::<Token![=>]>()?;
        let output = if input.peek(Brace) {
            ExpanderResult::Rust(group(input, Delimiter::Brace)?)
        } else if style == ProcMacroKind::FunctionLike && input.peek(kw::unknown) {
            input.parse::<kw::unknown>()?;
            ExpanderResult::Unknown
        } else if style == ProcMacroKind::FunctionLike && input.peek(kw::opaque) {
            input.parse::<kw::opaque>()?;
            let ty = group(input, Delimiter::Parenthesis)?;
            if ty.is_empty() {
                return Err(input.error("opaque output needs a type"));
            }
            ExpanderResult::Opaque(ty)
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
