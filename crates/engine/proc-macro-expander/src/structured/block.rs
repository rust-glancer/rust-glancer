//! Repetition and conditions inside a structured template.

use anyhow::Result;
use proc_macro2::{Delimiter as ProcDelimiter, TokenStream};
use rg_tt::{TopSubtree, tt::TopSubtreeBuilder};
use syn::parse::{ParseStream, Parser as _};

use super::{
    Bindings,
    choice::Choice,
    clauses::Clauses,
    scope::Scope,
    template::{RenderMode, Template},
    view::Document,
};
use crate::{
    descriptions::DescriptionNames,
    language::{RuleContext, group},
    tokens,
};

mod kw {
    syn::custom_keyword!(sep);
}

/// A `${...}` block whose clauses decide how often to emit its body and which
/// values to use each time. For example, `for f in s.fields sep(,) { ${f.ty} }`
/// can turn the fields of a struct into a comma-separated list of their types.
#[derive(Debug)]
pub(super) struct Block {
    clauses: Clauses,
    separator: TopSubtree,
    body: Choice<Template>,
}

impl Block {
    pub(super) fn parse(
        tokens: TokenStream,
        context: RuleContext<'_>,
        reads: Option<&DescriptionNames>,
    ) -> Result<Self> {
        Ok((|input: ParseStream| {
            let clauses = Clauses::parse(input, context)?;
            let separator = if input.peek(kw::sep) {
                input.parse::<kw::sep>()?;
                group(input, ProcDelimiter::Parenthesis)?
            } else {
                TokenStream::new()
            };
            let body = Choice::template(input, context, reads)?;
            let separator =
                tokens::token_tree(separator, context.span).map_err(|e| input.error(e))?;
            Ok(Self {
                clauses,
                separator,
                body,
            })
        })
        .parse2(tokens)?)
    }

    pub(super) fn check(&mut self, scope: &mut Scope) -> Result<()> {
        scope.local(|scope| {
            self.clauses.check(scope)?;
            self.body.check(scope, Template::check)
        })
    }

    pub(super) fn append(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        output: &mut TopSubtreeBuilder,
        mode: RenderMode,
    ) -> Result<bool> {
        let mut emitted = false;
        let rows = self.clauses.rows(doc, bindings)?;
        // An incomplete loop could silently shorten a generated parameter list.
        // Individual reads can still describe the arguments the loop did recognize.
        if !rows.complete && mode == RenderMode::Tokens {
            return Ok(false);
        }
        for row in rows.items {
            let Some(value) = self.body.render(doc, &row, mode)? else {
                if mode == RenderMode::Tokens {
                    return Ok(false);
                }
                continue;
            };
            if !value.iter().is_empty() {
                if emitted {
                    doc.call.append(output, &self.separator)?;
                }
                doc.call.append(output, &value)?;
                emitted = true;
            }
        }
        Ok(true)
    }
}
