//! Token conversion between the rule parser and the Rust macro matcher.
//! The matcher uses Rust Glancer's token trees for both the pattern and its input.

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter as ProcDelimiter, Spacing as ProcSpacing, TokenStream, TokenTree};
use rg_macro_expand::expander_limits::{MAX_DEPTH, MAX_TOKENS};
use rg_text::RustEdition;
use rg_tt::{
    Edition, Span, TokenOrigins, TopSubtree,
    syntax_bridge::SpanFactory,
    tt::{
        Delimiter, DelimiterKind, Ident, Leaf, Punct, Spacing, TopSubtreeBuilder, iter::TtIter,
        token_to_literal,
    },
};

/// Tokens written in a rule have an edition but no location in the caller's file.
/// Give them a synthetic origin so a generated name cannot be mistaken for a
/// captured name when the editor maps it back to source.
pub(crate) fn template_span(edition: RustEdition) -> Span {
    let edition = match edition {
        RustEdition::Edition2015 => Edition::Edition2015,
        RustEdition::Edition2018 => Edition::Edition2018,
        RustEdition::Edition2021 => Edition::Edition2021,
        RustEdition::Edition2024 => Edition::Edition2024,
    };
    let mut span = SpanFactory::body(0, 0, edition).span_for(0);
    span.origins = TokenOrigins::synthetic(0);
    span
}

/// Count groups and their contents without building a tree for the whole file.
pub(crate) fn check_limits(stream: TokenStream) -> Result<()> {
    fn count(stream: TokenStream, depth: usize, remaining: &mut usize) -> Result<()> {
        anyhow::ensure!(
            depth <= MAX_DEPTH,
            "expander token nesting exceeds {MAX_DEPTH}"
        );
        for token in stream {
            anyhow::ensure!(*remaining > 0, "expander token limit exceeded");
            *remaining -= 1;
            if let TokenTree::Group(group) = token {
                count(group.stream(), depth + 1, remaining)?;
            }
        }
        Ok(())
    }
    let mut remaining = MAX_TOKENS;
    count(stream, 0, &mut remaining)
}

pub(crate) fn token_tree(stream: TokenStream, span: Span) -> Result<TopSubtree> {
    fn append(
        builder: &mut TopSubtreeBuilder,
        stream: TokenStream,
        depth: usize,
        remaining: &mut usize,
        span: Span,
    ) -> Result<()> {
        anyhow::ensure!(
            depth <= MAX_DEPTH,
            "expander token nesting exceeds {MAX_DEPTH}"
        );
        for token in stream {
            anyhow::ensure!(*remaining > 0, "expander token limit exceeded");
            *remaining -= 1;
            match token {
                TokenTree::Ident(name) => {
                    builder.push(Leaf::Ident(Ident::new(&name.to_string(), span)))
                }
                TokenTree::Literal(value) => {
                    builder.push(Leaf::Literal(token_to_literal(&value.to_string(), span)))
                }
                TokenTree::Punct(punct) => builder.push(Leaf::Punct(Punct {
                    char: punct.as_char(),
                    span,
                    spacing: match punct.spacing() {
                        ProcSpacing::Alone => Spacing::Alone,
                        ProcSpacing::Joint => Spacing::Joint,
                    },
                })),
                TokenTree::Group(group) => {
                    builder.open(delimiter_kind(group.delimiter()), span);
                    append(builder, group.stream(), depth + 1, remaining, span)?;
                    builder.close(span);
                }
            }
        }
        Ok(())
    }
    let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(span));
    let mut remaining = MAX_TOKENS;
    append(&mut builder, stream, 0, &mut remaining, span)?;
    Ok(builder.build())
}

/// Unwrap one group from a match result. The braces divide outputs or captures
/// inside the matcher. The caller needs the tokens that were inside those braces.
pub(crate) fn take_group(input: &mut TtIter<'_>) -> Result<TopSubtree> {
    let (group, contents) = input
        .expect_subtree()
        .ok()
        .context("expected expander result group")?;
    Ok(TopSubtree::from_token_trees(
        Delimiter::invisible_spanned(group.delimiter.open),
        contents.remaining(),
    ))
}

pub(crate) fn delimiter_kind(delimiter: ProcDelimiter) -> DelimiterKind {
    match delimiter {
        ProcDelimiter::Parenthesis => DelimiterKind::Parenthesis,
        ProcDelimiter::Brace => DelimiterKind::Brace,
        ProcDelimiter::Bracket => DelimiterKind::Bracket,
        ProcDelimiter::None => DelimiterKind::Invisible,
    }
}
