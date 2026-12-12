//! A `.rge` file looks like `macro_rules!`, with `attr(...)` and `derive()` for
//! calls attached to Rust items. The parser checks the macro name and the kind
//! of input each arm accepts against the export declared in `bundle.toml`.

use anyhow::Result;
use proc_macro2::TokenStream;
use quote::quote;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{
    ExpanderRule,
    expander_limits::{MAX_BYTES, MAX_DEPTH},
};
use rg_syntax::{LexedStr, T};
use rg_tt::Span;
use syn::{
    ItemMacro, Token,
    ext::IdentExt as _,
    parse::{ParseStream, Parser as _},
};

use self::parse::{ParsedArm, SingleCapture};
pub(crate) use self::parse::{group, word};
use crate::{
    ExpanderDefinition, ExpanderResult,
    structured::{OwnerShape, StructuredArm},
    tokens,
};

mod parse;
#[cfg(test)]
mod tests;

#[derive(Debug)]
pub(crate) enum ArmOutputKind {
    Rust,
    Unknown,
    Opaque,
}

/// One alternative in the rule file. Ordinary patterns such as `$item:item`
/// go through the Rust macro matcher. A named shape such as `$s:named_struct`
/// gives a structured template access to the item's fields and attributes.
#[derive(Debug)]
pub(crate) enum Arm {
    Rust {
        rule: ExpanderRule,
        output_kind: ArmOutputKind,
        forwards_owner: bool,
    },
    Structured(StructuredArm),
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
                let arm: ParsedArm = input.parse()?;
                arms.push(Self::compile(arm, definition.kind, span).map_err(|e| input.error(e))?);
            }
            Ok(arms)
        })
        .parse2(source.mac.tokens)?;
        anyhow::ensure!(!arms.is_empty(), "expander needs at least one arm");
        Ok(arms)
    }

    fn compile(arm: ParsedArm, kind: ProcMacroKind, span: Span) -> Result<Self> {
        let ParsedArm {
            style,
            arguments,
            pattern,
            output,
            reads,
        } = arm;
        anyhow::ensure!(style == kind, "arm kind differs from manifest");
        let (output_kind, output) = match output {
            ExpanderResult::Rust(tokens) => (ArmOutputKind::Rust, tokens),
            ExpanderResult::Opaque(ty) => (ArmOutputKind::Opaque, ty),
            ExpanderResult::Unknown => (ArmOutputKind::Unknown, TokenStream::new()),
        };
        let capture = syn::parse2::<SingleCapture>(pattern.clone()).ok();

        // Returning just the captured item preserves its written body and parameter scope.
        let returns_capture = style == ProcMacroKind::Attribute
            && capture.as_ref().is_some_and(|capture| {
                (|input: ParseStream| {
                    input.parse::<Token![$]>()?;
                    word(input)
                })
                .parse2(output.clone())
                .is_ok_and(|name| name == capture.name)
            });
        if let Some(capture) = &capture
            && let Some(shape) = OwnerShape::parse(&capture.fragment)
        {
            anyhow::ensure!(
                style != ProcMacroKind::FunctionLike,
                "structured views require an owner"
            );
            return Ok(Self::Structured(StructuredArm::compile(
                capture.name.clone(),
                shape,
                arguments,
                output,
                reads,
                span,
                returns_capture,
            )?));
        }

        let forwards_owner = returns_capture && capture.is_some_and(|c| c.fragment == "item");
        let matcher = match arguments {
            Some(args) => quote!((#args)(#pattern)),
            None => pattern,
        };
        let matcher = tokens::token_tree(matcher, span)?;
        // Both templates share captures. Transcribe them together in separate groups.
        let template = tokens::token_tree(quote!({#output} {#reads}), span)?;
        let rule = ExpanderRule::compile(&matcher, &template)?;
        Ok(Self::Rust {
            rule,
            output_kind,
            forwards_owner,
        })
    }
}
