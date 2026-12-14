//! A named rule has one export. A shared rule starts with a table such as
//! `exports $Trait($op) { Add(add), Sub(sub) }`. Each row supplies identifiers
//! while we compile the same arms for the corresponding manifest entry.

use std::collections::{BTreeMap, BTreeSet};

use proc_macro2::{Group, Ident, TokenStream, TokenTree};
use rg_macro_expand::ExpanderRule;
use rg_tt::Span;
use syn::{Token, ext::IdentExt as _, parse::ParseStream, token::Paren};

use super::{RuleLocation, word};
use crate::structured::OwnerShape;

pub(super) struct Export {
    pub(super) location: RuleLocation,
    pub(super) parameters: BTreeMap<String, Ident>,
}

impl Export {
    pub(super) fn parse_table(input: ParseStream<'_>) -> syn::Result<BTreeMap<String, Self>> {
        let keyword = input.call(Ident::parse_any)?;
        if keyword != "exports" {
            return Err(syn::Error::new(keyword.span(), "expected exports table"));
        }
        let mut parameters = Vec::new();
        if input.peek(Token![$]) {
            input.parse::<Token![$]>()?;
            parameters.push(input.parse::<Ident>()?);
            if input.peek(Paren) {
                let columns;
                syn::parenthesized!(columns in input);
                parameters.extend(columns.parse_terminated(
                    |col| {
                        col.parse::<Token![$]>()?;
                        col.parse::<Ident>()
                    },
                    Token![,],
                )?);
            }
        }
        let mut names = BTreeSet::new();
        for name in &parameters {
            if !names.insert(name.to_string()) {
                return Err(syn::Error::new(
                    name.span(),
                    format!("duplicate export parameter {name}"),
                ));
            }
        }

        let rows;
        syn::braced!(rows in input);
        let mut exports = BTreeMap::new();
        while !rows.is_empty() {
            let name = rows.call(Ident::parse_any)?;
            let mut values = Vec::new();
            if !parameters.is_empty() {
                values.push(name.clone());
            }
            if rows.peek(Paren) {
                let args;
                syn::parenthesized!(args in rows);
                values.extend(args.parse_terminated(Ident::parse_any, Token![,])?);
            }
            if values.len() != parameters.len() {
                return Err(syn::Error::new(
                    name.span(),
                    format!("wrong number of identifiers for {name}"),
                ));
            }
            let export = Self {
                location: RuleLocation::new(name.span()),
                parameters: parameters
                    .iter()
                    .map(ToString::to_string)
                    .zip(values)
                    .collect(),
            };
            if exports.insert(name.unraw().to_string(), export).is_some() {
                return Err(syn::Error::new(
                    name.span(),
                    format!("duplicate export {name}"),
                ));
            }
            if rows.is_empty() {
                break;
            }
            rows.parse::<Token![,]>()?;
        }
        Ok(exports)
    }
}

/// The inputs shared by all parts of one rule during compilation. Compiled
/// templates contain literal identifiers and never need to look up a row.
#[derive(Clone, Copy)]
pub(crate) struct RuleContext<'a> {
    pub(crate) span: Span,
    pub(super) parameters: &'a BTreeMap<String, Ident>,
}

impl RuleContext<'_> {
    pub(crate) fn has_parameters(self) -> bool {
        !self.parameters.is_empty()
    }

    pub(crate) fn parameter(self, name: &Ident) -> Option<Ident> {
        if self.parameters.is_empty() {
            return None;
        }
        let mut value = self.parameters.get(&name.to_string())?.clone();
        value.set_span(name.span());
        Some(value)
    }

    pub(crate) fn binding(self, input: ParseStream<'_>) -> syn::Result<String> {
        let at = input.span();
        let name = word(input)?;
        if self.parameters.contains_key(&name) {
            return Err(syn::Error::new(
                at,
                format!("${name} is reserved by the exports table"),
            ));
        }
        Ok(name)
    }

    /// Patterns need literals before the Rust matcher sees them.
    pub(crate) fn pattern(self, tokens: TokenStream) -> syn::Result<TokenStream> {
        self.substitute(tokens, true)
    }

    /// In `note($name, $help)` the description supplied by the table is
    /// already known, even when the name still depends on the invocation.
    pub(crate) fn read_arguments(self, tokens: TokenStream) -> syn::Result<TokenStream> {
        self.substitute(tokens, false)
    }

    fn substitute(self, tokens: TokenStream, pattern: bool) -> syn::Result<TokenStream> {
        if self.parameters.is_empty() {
            return Ok(tokens);
        }
        let mut input = tokens.into_iter().collect::<Vec<_>>().into_iter();
        let mut output = TokenStream::new();
        while let Some(token) = input.next() {
            match token {
                TokenTree::Group(g) => {
                    let mut group =
                        Group::new(g.delimiter(), self.substitute(g.stream(), pattern)?);
                    group.set_span(g.span());
                    output.extend([TokenTree::Group(group)]);
                }
                TokenTree::Punct(ref p)
                    if p.as_char() == '$'
                        && let [TokenTree::Ident(name), rest @ ..] = input.as_slice()
                        && let Some(value) = self.parameter(name) =>
                {
                    // `$op:ident` would shadow the column. In `$op: $ty:ty`
                    // and `$op: u8` the colon is part of the expected input.
                    if pattern
                        && let [TokenTree::Punct(colon), TokenTree::Ident(fragment), ..] = rest
                        && colon.as_char() == ':'
                        && self.is_fragment(&fragment.to_string())
                    {
                        return Err(syn::Error::new(
                            name.span(),
                            format!("${name} is reserved by the exports table"),
                        ));
                    }
                    input.next();
                    output.extend([TokenTree::Ident(value)]);
                }
                other => output.extend([other]),
            }
        }
        Ok(output)
    }

    fn is_fragment(self, name: &str) -> bool {
        name == "tokens"
            || OwnerShape::parse(name).is_some()
            || ExpanderRule::is_fragment(name, self.span)
    }
}
