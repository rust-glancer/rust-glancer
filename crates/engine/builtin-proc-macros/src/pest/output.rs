use proc_macro2::Ident;
use quote::quote;
use rg_syntax::{AstNode as _, Edition, SourceFile};
use rg_tt::{Span, TopSubtree};
use syn::DeriveInput;

use super::grammar::Grammar;
use crate::builtin::generated_tokens;

impl Grammar {
    /// Emit the enum and trait impl that callers see. The signatures suffice for analysis.
    pub(super) fn expand(&self, input: &DeriveInput, site: Span) -> Option<TopSubtree> {
        let mut variants = Vec::new();
        if self.uses_eoi {
            variants.push(quote!(
                #[doc = "End-of-input"]
                EOI
            ));
        }
        for rule in &self.rules {
            let name = syn::parse_str::<Ident>(&format!("r#{}", rule.name)).ok()?;
            let docs = &rule.docs;
            let docs = (!docs.is_empty()).then(|| quote!(#[doc = #docs]));
            variants.push(quote!(#docs #name));
        }

        let docs = &self.docs;
        let docs = (!docs.is_empty()).then(|| quote!(#[doc = #docs]));
        let non_exhaustive = input
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("non_exhaustive"))
            .then(|| quote!(#[non_exhaustive]));
        let name = &input.ident;
        let (impl_generics, type_generics, where_clause) = input.generics.split_for_impl();
        let output = quote! {
            #docs
            #non_exhaustive
            #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
            pub enum Rule { #(#variants),* }

            impl Rule {
                pub fn all_rules() -> &'static [Rule] { ::core::unimplemented!() }
            }

            impl #impl_generics ::pest::Parser<Rule> for #name #type_generics #where_clause {
                fn parse<'i>(
                    rule: Rule,
                    input: &'i str,
                ) -> ::core::result::Result<::pest::iterators::Pairs<'i, Rule>, ::pest::error::Error<Rule>> {
                    ::core::unimplemented!()
                }
            }
        };
        let syntax = SourceFile::parse(&output.to_string(), Edition::CURRENT)
            .ok()
            .ok()?;
        generated_tokens(syntax.syntax(), site)
    }
}
