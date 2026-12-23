//! A `.rge` file looks like `macro_rules!`, with `attr(...)` and `derive()` for
//! calls attached to Rust items. The parser checks the macro name and the kind
//! of input each arm accepts against the export declared in `bundle.toml`.

use std::{
    cell::Cell,
    collections::{BTreeMap, BTreeSet},
};

use anyhow::Result;
use proc_macro2::TokenStream;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::expander_limits::{MAX_BYTES, MAX_DEPTH};
use rg_syntax::{LexedStr, T};
use rg_text::RustEdition;
use syn::{
    ItemMacro,
    ext::IdentExt as _,
    parse::{ParseStream, Parser as _},
};

use self::{
    exports::Export,
    parse::{ParsedArm, SingleCapture},
};
pub(crate) use self::{
    exports::RuleContext,
    parse::{group, word},
};
use crate::{
    ExpanderDefinition,
    structured::{Arm, OwnerShape},
    tokens,
};

mod exports;
mod parse;
#[cfg(test)]
mod tests;

#[derive(Debug, Clone, Copy)]
pub(crate) enum ArmOutputKind {
    Rust,
    Attribute(crate::AttributeEffect),
    Unknown,
    Opaque,
}

/// All exports in one file share the same body. Each export supplies its
/// own parameters when we compile the arms.
pub(crate) struct RuleFile {
    exports: BTreeMap<String, Export>,
    body: TokenStream,
}

impl RuleFile {
    pub(crate) fn parse(text: &str, edition: RustEdition) -> Result<Self> {
        anyhow::ensure!(text.len() <= MAX_BYTES, "expander file too large");
        let span = tokens::template_span(edition);
        // Count delimiters on the flat token stream before handing nested groups
        // to the parser. This also leaves delimiters inside literals out of the count.
        let lexed = LexedStr::new(span.ctx.edition(), text);
        let mut depth = 0usize;
        for i in 0..lexed.len() {
            match lexed.kind(i) {
                T!['('] | T!['['] | T!['{'] => {
                    depth += 1;
                    anyhow::ensure!(depth <= MAX_DEPTH, "expander template nested too deeply");
                }
                T![')'] | T![']'] | T!['}'] => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        let source: ItemMacro = syn::parse_str(text)?;
        anyhow::ensure!(
            source.mac.path.is_ident("macro_rules"),
            "expected macro_rules!"
        );
        // The flat lexer and the parser can disagree about delimiters in literals.
        tokens::check_limits(source.mac.tokens.clone())?;
        if let Some(name) = source.ident {
            return Ok(Self {
                exports: BTreeMap::from([(name.unraw().to_string(), Export::default())]),
                body: source.mac.tokens,
            });
        }
        Ok((|input: ParseStream| {
            Ok(Self {
                exports: Export::parse_table(input)?,
                body: input.parse()?,
            })
        })
        .parse2(source.mac.tokens)?)
    }

    pub(crate) fn check_exports<'a>(&self, declared: impl Iterator<Item = &'a str>) -> Result<()> {
        let mut remaining = self
            .exports
            .keys()
            .map(String::as_str)
            .collect::<BTreeSet<_>>();
        for name in declared {
            anyhow::ensure!(remaining.remove(name), "missing export {name}");
        }
        if let Some(name) = remaining.first() {
            anyhow::bail!("no manifest entry uses {name} from this file");
        }
        Ok(())
    }

    pub(crate) fn compile(&self, definition: &ExpanderDefinition) -> Result<(Vec<Arm>, bool)> {
        let Some(export) = self.exports.get(definition.export.as_str()) else {
            anyhow::bail!(
                "expected macro_rules! {} or a matching export",
                definition.export
            )
        };
        // A path can be nested in any template, including one inside a read.
        // Collect this while parsing so most rules need no project lookup.
        let needs_dependencies = Cell::new(false);
        let context = RuleContext {
            span: tokens::template_span(definition.edition),
            parameters: &export.parameters,
            needs_dependencies: &needs_dependencies,
        };
        let arms = (|input: ParseStream| {
            let mut arms = Vec::new();
            while !input.is_empty() {
                if arms.len() >= 128 {
                    return Err(input.error("too many expander arms"));
                }
                let compiled = Self::compile_arm(input, definition, context)
                    .map_err(|error| input.error(format!("arm {}: {error:#}", arms.len() + 1)))?;
                arms.push(compiled);
            }
            Ok(arms)
        })
        .parse2(self.body.clone())?;
        anyhow::ensure!(!arms.is_empty(), "expander needs at least one arm");
        Ok((arms, needs_dependencies.get()))
    }

    fn compile_arm(
        input: ParseStream<'_>,
        definition: &ExpanderDefinition,
        context: RuleContext<'_>,
    ) -> Result<Arm> {
        let ParsedArm {
            style,
            arguments,
            pattern,
            output,
            reads,
        } = ParsedArm::parse(input, context)?;
        anyhow::ensure!(style == definition.kind, "arm kind differs from manifest");
        let owner = syn::parse2::<SingleCapture>(pattern.clone())
            .ok()
            .and_then(|c| OwnerShape::parse(&c.fragment).map(|shape| (c.name, shape)));
        anyhow::ensure!(
            owner.is_none() || style != ProcMacroKind::FunctionLike,
            "structured views require an owner"
        );

        let matcher = match arguments {
            Some(args) if owner.is_some() => Some(args),
            Some(args) => Some(quote::quote!((#args)(#pattern))),
            None if owner.is_some() => None,
            None => Some(pattern),
        };
        Arm::compile(
            owner,
            matcher,
            output,
            reads,
            context,
            &definition.description_names,
        )
    }
}
