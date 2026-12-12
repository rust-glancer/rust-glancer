//! A `.rge` file looks like `macro_rules!`, with `attr(...)` and `derive()` for
//! calls attached to Rust items. The parser checks the macro name and the kind
//! of input each arm accepts against the export declared in `bundle.toml`.

use std::fmt;

use anyhow::Result;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{
    ExpanderRule,
    expander_limits::{MAX_BYTES, MAX_DEPTH},
};
use rg_syntax::{LexedStr, T};
use rg_tt::Span;
use syn::{
    ItemMacro,
    ext::IdentExt as _,
    parse::{ParseStream, Parser as _},
};

use self::parse::{ParsedArm, ParsedOutput, SingleCapture};
pub(crate) use self::parse::{group, word};
use crate::{
    ExpanderDefinition,
    structured::{OwnerShape, StructuredArm, StructuredOutput},
    tokens,
};

mod parse;
#[cfg(test)]
mod tests;

/// A position in the rule file. This is independent of the caller spans
/// carried by generated Rust. Do not retain proc_macro2 spans across files.
#[derive(Debug, Clone, Copy)]
pub(crate) struct RuleLocation {
    line: u32,
    column: u32,
}

impl RuleLocation {
    pub(crate) fn new(span: proc_macro2::Span) -> Self {
        let at = span.start();
        // The file size limit bounds both numbers.
        Self {
            line: at.line as u32,
            column: at.column as u32 + 1,
        }
    }
}

impl fmt::Display for RuleLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "at {}:{}", self.line, self.column)
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ArmOutputKind {
    Rust,
    Attribute(crate::AttributeEffect),
    Unknown,
    Opaque,
}

#[derive(Debug)]
pub(crate) enum Arm {
    Rust {
        rule: ExpanderRule,
        kind: ArmOutputKind,
    },
    Structured(Box<StructuredArm>),
}

impl Arm {
    pub(crate) fn compile_all(definition: &ExpanderDefinition) -> Result<Vec<Self>> {
        anyhow::ensure!(
            definition.rules.len() <= MAX_BYTES,
            "expander file too large"
        );
        let span = tokens::template_span(definition.edition);
        // Count delimiters on the flat token stream before handing nested groups
        // to the parser. This also leaves delimiters inside literals out of the count.
        let lexed = LexedStr::new(span.ctx.edition(), &definition.rules);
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
        // proc_macro2 keeps source text for span lookups on this thread.
        // Arms contain only our own tokens once compilation is over. It is
        // safe to release the previous source before starting the next file.
        proc_macro2::extra::invalidate_current_thread_spans();
        let source: ItemMacro = syn::parse_str(&definition.rules)?;
        anyhow::ensure!(
            source.mac.path.is_ident("macro_rules")
                && source
                    .ident
                    .as_ref()
                    .is_some_and(|n| n.unraw() == definition.export.as_str()),
            "expected macro_rules! {}",
            definition.export
        );
        // Check the whole rule before compiling individual arms. The parser and
        // the flat lexer can disagree about which delimiters belong to literals.
        tokens::check_limits(source.mac.tokens.clone())?;
        let arms = (|input: ParseStream| {
            let mut arms = Vec::new();
            while !input.is_empty() {
                if arms.len() >= 128 {
                    return Err(input.error("too many expander arms"));
                }
                let start = input.span();
                let compiled = ParsedArm::parse(input, span)
                    .map_err(anyhow::Error::from)
                    .and_then(|arm| Self::compile(arm, definition, span))
                    .map_err(|error| {
                        let at = error
                            .downcast_ref::<syn::Error>()
                            .map_or(start, syn::Error::span);
                        let error = if error.is::<RuleLocation>() {
                            error
                        } else {
                            error.context(RuleLocation::new(at))
                        };
                        syn::Error::new(at, format!("arm {} {error:#}", arms.len() + 1))
                    })?;
                arms.push(compiled);
            }
            Ok(arms)
        })
        .parse2(source.mac.tokens)?;
        anyhow::ensure!(!arms.is_empty(), "expander needs at least one arm");
        Ok(arms)
    }

    fn compile(arm: ParsedArm, definition: &ExpanderDefinition, span: Span) -> Result<Self> {
        let ParsedArm {
            style,
            arguments,
            pattern,
            output,
            reads,
        } = arm;
        anyhow::ensure!(style == definition.kind, "arm kind differs from manifest");
        let capture = syn::parse2::<SingleCapture>(pattern.clone()).ok();

        let owner = capture
            .as_ref()
            .and_then(|c| OwnerShape::parse(&c.fragment).map(|shape| (c.name.clone(), shape)));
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
        let output = match output {
            ParsedOutput::Conditional(output) => output,
            ParsedOutput::Template(kind, tokens) => StructuredOutput::compile(kind, tokens, span)?,
        };
        StructuredArm::compile(
            owner,
            matcher,
            output,
            reads,
            span,
            &definition.description_names,
        )
    }
}
