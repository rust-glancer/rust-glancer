//! Reading comma-separated macro arguments with `entries(...)` and `entry(...)`.
//! In `key = Result<A, B>, skip`, the first comma belongs to the type. A Rust
//! fragment matcher can consume the whole type and leave `skip` for the next step.

use anyhow::Result;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::quote;
use rg_macro_expand::{ExpanderMatcher, MatcherInput};
use rg_tt::{Span, TopSubtree, tt::Delimiter as TtDelimiter};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
};

use super::{
    CapturePattern, Document, Selection, Value,
    capture::Matcher,
    scope::{Record, Shape},
};
use crate::{
    language::{group, word},
    tokens,
};

// Rules can refer to the first token of an entry even when the pattern uses a literal key.
const HEAD_CAPTURE: &str = "head";

#[derive(Debug)]
struct EntryPattern {
    head: Option<String>,
    pattern: CapturePattern,
}

impl EntryPattern {
    fn compile(tokens: TokenStream, span: Span) -> Result<Self> {
        let head = match tokens.clone().into_iter().next() {
            Some(TokenTree::Ident(id)) => Some(id.to_string()),
            _ => None,
        };
        Ok(Self {
            head,
            pattern: Matcher::entry(tokens, span)?,
        })
    }
}

/// The patterns for entries a rule wants to capture, plus patterns for entries it
/// can safely skip. `entries` collects the matching rows. `entry` returns a named
/// capture as soon as it finds the first match.
#[derive(Debug)]
pub(super) struct EntrySelector {
    patterns: Vec<EntryPattern>,
    skip: Vec<ExpanderMatcher>,
    capture: Option<String>,
}

impl EntrySelector {
    pub(super) fn parse(stream: TokenStream, single: bool, span: Span) -> Result<Self> {
        let (capture, patterns) = (|args: ParseStream| {
            let capture = if single {
                let name = word(args)?;
                args.parse::<Token![,]>()?;
                Some(name)
            } else {
                None
            };
            let mut patterns = Vec::new();
            loop {
                patterns.push(group(args, Delimiter::Parenthesis)?);
                if args.is_empty() {
                    break;
                }
                args.parse::<Token![,]>()?;
            }
            Ok((capture, patterns))
        })
        .parse2(stream)?;
        let patterns = patterns
            .into_iter()
            .map(|pattern| EntryPattern::compile(pattern, span))
            .collect::<Result<Vec<_>>>()?;
        for entry in &patterns {
            let fields = &entry.pattern.fields;
            anyhow::ensure!(
                !fields.contains_key(HEAD_CAPTURE),
                "entry capture head is reserved"
            );
            if let Some(capture) = &capture {
                anyhow::ensure!(
                    capture == HEAD_CAPTURE || fields.get(capture).is_some_and(Vec::is_empty),
                    "missing entry capture {capture}"
                );
            }
        }
        let compile = |pattern| ExpanderMatcher::compile(&tokens::token_tree(pattern, span)?);
        Ok(Self {
            patterns,
            skip: vec![
                // A meta expression can read the '<' in a generic type as a comparison
                // and stop at its first comma. Try the complete type first.
                compile(quote!($key:ident = $ty:ty))?,
                compile(quote!($meta:meta))?,
                compile(quote!($key:ident $(. $part:ident)+))?,
            ],
            capture,
        })
    }

    pub(super) fn shape(&self) -> Result<Shape> {
        anyhow::ensure!(!self.patterns.is_empty(), "expected an entry pattern");
        if self.capture.is_some() {
            return Ok(Shape::Tokens);
        }
        let mut alternatives = Vec::new();
        for entry in &self.patterns {
            let mut fields = entry.pattern.fields.clone();
            fields.insert(HEAD_CAPTURE.into(), Vec::new());
            alternatives.push(Record {
                head: entry.head.clone(),
                fields,
            });
        }
        Ok(Shape::List(Box::new(Shape::Record(alternatives))))
    }

    pub(super) fn select(&self, doc: &Document<'_>, tokens: &TopSubtree) -> Result<Value> {
        let mut matches = Selection::complete(Vec::new());
        let mut input = MatcherInput::new(tokens);
        'entries: while let Some(head) = input.remaining().iter().next_as_view() {
            for entry in &self.patterns {
                let Some(mut captures) = entry.pattern.match_prefix(&mut input, ',', doc)? else {
                    continue;
                };

                // Literal keys have no matcher variable. Keep their first written token
                // so a rule can document exactly this occurrence of e.g. `durability`.
                doc.call.spend(head.len())?;
                captures.insert(
                    HEAD_CAPTURE.into(),
                    Value::from(TopSubtree::from_token_trees(
                        TtDelimiter::invisible_spanned(doc.call.site),
                        head,
                    )),
                );
                if let Some(name) = &self.capture {
                    return Ok(captures
                        .remove(name)
                        .expect("capture checked at compile time"));
                }
                matches.items.push(Value::Record(captures.into()));
                continue 'entries;
            }

            // Skipping an entry only advances the cursor. Its captures are never rendered.
            for skip in &self.skip {
                if skip
                    .match_prefix(&mut input, ',', doc.call.site, &doc.call.work)?
                    .is_some()
                {
                    continue 'entries;
                }
            }

            // In `@custom, skip` the matcher cannot establish where the first entry ends.
            doc.call.incomplete.set(true);
            matches.complete = false;
            break;
        }
        Ok(match &self.capture {
            None => Value::from(matches),
            Some(_) if matches.complete => Value::from(doc.call.empty()),
            Some(_) => Value::Unknown,
        })
    }
}
