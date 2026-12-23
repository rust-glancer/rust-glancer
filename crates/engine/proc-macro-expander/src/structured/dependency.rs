//! Paths chosen by the macro based on what the caller can import.
//! `crate_path(runtime, ::facade::runtime)` checks the Rust names as written.
//! `package_path("my-runtime", "my-facade"::runtime)` follows Cargo renames.

use anyhow::Result;
use proc_macro2::TokenStream;
use rg_tt::{
    Span, TopSubtree,
    tt::{Ident, Leaf, TopSubtreeBuilder},
};
use syn::{
    Token,
    ext::IdentExt as _,
    parse::{ParseStream, Parser as _},
};

use super::name::Name;
use crate::{expander::Invocation, language::word, tokens};

#[derive(Debug)]
struct Alternative {
    key: String,
    prefix: TopSubtree,
    root: Ident,
    suffix: TopSubtree,
}

#[derive(Debug)]
pub(super) struct DependencyPath {
    by_package: bool,
    alternatives: Box<[Alternative]>,
}

impl DependencyPath {
    pub(super) fn parse(stream: TokenStream, span: Span) -> Result<Self> {
        Ok((|input: ParseStream| {
            let by_package = word(input)? == "package_path";
            let args;
            syn::parenthesized!(args in input);
            let mut alternatives = Vec::new();
            while !args.is_empty() {
                let prefix = args.parse::<Option<Token![::]>>()?;
                let key = if by_package {
                    args.parse::<syn::LitStr>()?.value()
                } else {
                    args.parse::<syn::Ident>()?.unraw().to_string()
                };
                let root = Name::identifier(&key.replace('-', "_"), span, span)
                    .map_err(|_| args.error("invalid dependency name"))?;
                let mut suffix = TokenStream::new();
                while args.peek(Token![::]) {
                    args.parse::<Token![::]>()?;
                    let segment = args.parse::<syn::Ident>()?;
                    suffix.extend(quote::quote!(::#segment));
                }
                alternatives.push(Alternative {
                    key,
                    prefix: tokens::token_tree(quote::quote!(#prefix), span)
                        .map_err(|e| args.error(e))?,
                    root,
                    suffix: tokens::token_tree(suffix, span).map_err(|e| args.error(e))?,
                });
                if !args.is_empty() {
                    args.parse::<Token![,]>()?;
                }
            }
            if alternatives.is_empty() {
                return Err(args.error("expected at least one dependency path"));
            }
            Ok(Self {
                by_package,
                alternatives: alternatives.into_boxed_slice(),
            })
        })
        .parse2(stream)?)
    }

    pub(super) fn append(
        &self,
        call: &Invocation<'_>,
        output: &mut TopSubtreeBuilder,
    ) -> Result<()> {
        // With no known dependency, keep the first spelling. The caller
        // may have supplied that name with a local `use` or `extern crate`.
        let mut selected = &self.alternatives[0];
        let mut renamed = None;
        if let Some(dependencies) = call.dependencies {
            for path in &self.alternatives {
                call.spend(1)?;
                if self.by_package {
                    let Some(alias) = dependencies.crate_for_package(&path.key) else {
                        continue;
                    };
                    if alias != path.root.sym.as_str() {
                        call.spend(alias.len())?;
                        renamed = Some(Name::identifier(alias, path.root.span, path.root.span)?);
                    }
                } else if !dependencies.has_crate(&path.key) {
                    continue;
                }
                selected = path;
                break;
            }
        }
        call.append(output, &selected.prefix)?;
        output.push(Leaf::Ident(
            renamed.unwrap_or_else(|| selected.root.clone()),
        ));
        call.append(output, &selected.suffix)
    }
}
