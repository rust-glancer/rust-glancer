//! Source locations for expander tests. A case can check that a read or hover
//! note points back to the expected spelling in its input.

use std::ops::Range;

use anyhow::{Context as _, Result};
use rg_syntax::{AstNode as _, SourceFile, TextRange, TextSize, ast};
use rg_tt::{
    Edition, Span, TopSubtree,
    span::ExpanderInputSource,
    syntax_bridge::syntax_node_to_token_tree_with_span,
    tt::{Delimiter, DelimiterKind, TokenTree},
};

use crate::{ExpanderDefinition, ExpanderInputRead, ExpanderInputReadKind, ExpanderNote};

const TEST_PACKAGE: u32 = 1;
const OWNER: u32 = 1;
const ARGUMENTS: u32 = 2;

/// The two pieces of source a case can supply. For an attribute macro, `owner`
/// holds the annotated item and `arguments` holds the text inside the attribute.
/// Each gets a different file ID because offsets in both strings start at zero.
pub(super) struct TestInput<'a> {
    pub(super) owner: &'a str,
    pub(super) arguments: &'a str,
}

impl TestInput<'_> {
    pub(super) fn token_trees(&self) -> Result<(TopSubtree, TopSubtree)> {
        Ok((
            Self::tokens(self.owner, OWNER)?,
            Self::tokens(self.arguments, ARGUMENTS)?,
        ))
    }

    fn tokens(text: &str, file: u32) -> Result<TopSubtree> {
        // A macro call lets the Rust parser read arbitrary arguments such as
        // `skip(request)` as a token tree. Subtract the wrapper length so a read
        // still points at `request` in the original input string.
        const PREFIX: &str = "test_input!{";
        let wrapped = format!("{PREFIX}{text}}}");
        let input = SourceFile::parse(&wrapped, Edition::Edition2024);
        let tree = input
            .syntax_node()
            .descendants()
            .find_map(ast::TokenTree::cast)
            .context("invalid Rust input")?;
        let source = ExpanderInputSource::new(TEST_PACKAGE, file, 0, Edition::Edition2024);
        let offset = |n: TextSize| u32::from(n).saturating_sub(PREFIX.len() as u32).into();
        let tree = syntax_node_to_token_tree_with_span(&tree, &mut |range| {
            source.span(TextRange::new(offset(range.start()), offset(range.end())))
        });
        Ok(TopSubtree::from_token_trees(
            Delimiter::invisible_spanned(source.span(TextRange::default())),
            tree.view().token_trees(),
        ))
    }

    pub(super) fn role_spelling(&self, role: &ExpanderInputRead) -> Result<String> {
        let role_name = match role.kind {
            ExpanderInputReadKind::Parameter => "parameter",
            ExpanderInputReadKind::ModulePath => "module",
            ExpanderInputReadKind::ValuePath => "value",
            ExpanderInputReadKind::TypePath => "type_path",
            ExpanderInputReadKind::WherePredicates => "where_in_string",
            ExpanderInputReadKind::Expr => "expr",
            ExpanderInputReadKind::Type => "ty",
        };
        // Compare the caller's spelling. The matcher may wrap fragments in invisible
        // delimiters or add parentheses to preserve their precedence.
        let mut ranges = Vec::new();
        for token in role.tokens.view().token_trees().iter_flat_tokens() {
            let mut add = |span: Span| {
                if span.anchor.package == TEST_PACKAGE
                    && let Some(range) = span.expander_input_range()
                {
                    ranges.push((
                        span.anchor.file_id.raw_file_id(),
                        u32::from(range.start()),
                        u32::from(range.end()),
                    ));
                }
            };
            match token {
                TokenTree::Leaf(leaf) => add(*leaf.span()),
                TokenTree::Subtree(sub) if sub.delimiter.kind != DelimiterKind::Invisible => {
                    add(sub.delimiter.open);
                    add(sub.delimiter.close);
                }
                _ => {}
            }
        }
        anyhow::ensure!(!ranges.is_empty(), "role has no source token");
        // A template can join a runtime path from the arguments with a variant from
        // a field helper. Compare each piece against the input it actually came from.
        let source = |file| {
            if file == OWNER {
                self.owner
            } else {
                self.arguments
            }
        };
        let mut pieces: Vec<(u32, usize, usize)> = Vec::new();
        for (file, start, end) in ranges {
            let (start, end) = (start as usize, end as usize);
            if let Some((previous, lo, hi)) = pieces.last_mut()
                && *previous == file
                && (start <= *hi && end >= *lo
                    || source(file)
                        .get(*hi..start)
                        .is_some_and(|gap| gap.trim().is_empty()))
            {
                *lo = (*lo).min(start);
                *hi = (*hi).max(end);
            } else {
                pieces.push((file, start, end));
            }
        }
        let mut spelling = role_name.to_owned();
        for (file, start, end) in pieces {
            spelling.push(' ');
            spelling.push_str(source(file).get(start..end).context("invalid role range")?);
        }
        Ok(spelling)
    }

    pub(super) fn note_spelling(
        &self,
        note: &ExpanderNote,
        definition: &ExpanderDefinition,
    ) -> Result<String> {
        let source = match note.token.anchor.file_id.raw_file_id() {
            OWNER => self.owner,
            ARGUMENTS => self.arguments,
            _ => anyhow::bail!("note has no input token"),
        };
        let range = note
            .token
            .expander_input_range()
            .context("note used a template token")?;
        let spelling = source
            .get(Range::<usize>::from(range))
            .context("invalid note range")?;
        Ok(format!(
            "{} {spelling}",
            definition.description_names[note.description_id]
        ))
    }
}
