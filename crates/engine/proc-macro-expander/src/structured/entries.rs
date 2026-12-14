//! Reading comma-separated macro arguments with `entries(...)` and `entry(...)`.
//! In `key = Result<A, B>, skip`, the first comma belongs to the type. A Rust
//! fragment matcher can consume the whole type and leave `skip` for the next step.

use anyhow::Result;
use proc_macro2::{Delimiter, TokenStream, TokenTree};
use quote::quote;
use rg_tt::{Span, TopSubtree, tt::Delimiter as TtDelimiter};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
};

use super::{
    CapturePattern, Captures, Document, Selection, Value,
    capture::Matcher,
    scope::{Record, Shape},
};
use crate::language::{group, word};

// Rules can refer to the first token of an entry even when the pattern uses a literal key.
const HEAD_CAPTURE: &str = "head";

struct EntryMatch {
    captures: Captures,
    remaining: TopSubtree,
}

#[derive(Debug)]
struct EntryPattern {
    head: Option<String>,
    pattern: CapturePattern,
    tail: String,
}

impl EntryPattern {
    fn compile(tokens: TokenStream, span: Span) -> Result<Self> {
        let head = match tokens.clone().into_iter().next() {
            Some(TokenTree::Ident(id)) => Some(id.to_string()),
            _ => None,
        };
        let (pattern, tail) = Matcher::entry(tokens, span)?;
        Ok(Self {
            head,
            pattern,
            tail,
        })
    }

    fn record(&self) -> Record {
        let mut fields = self.pattern.fields();
        fields.remove(&self.tail);
        Record {
            head: self.head.clone(),
            fields,
        }
    }

    /// Match one entry and return the tokens after its comma.
    fn match_prefix(
        patterns: &[Self],
        doc: &Document<'_>,
        tokens: &TopSubtree,
    ) -> Result<Option<EntryMatch>> {
        for pattern in patterns {
            doc.call.spend(tokens.view().token_trees().len())?;
            let Some(mut captures) = pattern.pattern.captures(tokens, doc)? else {
                continue;
            };
            let Some(Value::Repeated(tail)) = captures.remove(&pattern.tail) else {
                unreachable!("entry matcher captures an optional tail");
            };
            let remaining = match tail.first() {
                Some(tokens) => tokens.tokens(doc)?.expect("captured entry tail"),
                None => doc.call.empty(),
            };
            anyhow::ensure!(
                remaining.view().token_trees().len() < tokens.view().token_trees().len(),
                "empty option pattern"
            );
            return Ok(Some(EntryMatch {
                captures,
                remaining,
            }));
        }
        Ok(None)
    }
}

/// The patterns for entries a rule wants to capture, plus patterns for entries it
/// can safely skip. `entries` collects the matching rows. `entry` returns a named
/// capture as soon as it finds the first match.
#[derive(Debug)]
pub(super) struct EntrySelector {
    patterns: Vec<EntryPattern>,
    skip: Vec<EntryPattern>,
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
        let compile = |pattern| EntryPattern::compile(pattern, span);
        let patterns = patterns
            .into_iter()
            .map(compile)
            .collect::<Result<Vec<_>>>()?;
        for pattern in &patterns {
            let record = pattern.record();
            anyhow::ensure!(
                !record.fields.contains_key(HEAD_CAPTURE),
                "entry capture head is reserved"
            );
            if let Some(capture) = &capture {
                anyhow::ensure!(
                    capture == HEAD_CAPTURE
                        || record.fields.get(capture).is_some_and(Vec::is_empty),
                    "missing entry capture {capture}"
                );
            }
        }
        Ok(Self {
            patterns,
            skip: vec![
                // A meta expression can read the '<' in a generic type as a comparison
                // and stop at its first comma. Try the complete type first.
                compile(quote!($__rg_key:ident = $__rg_ty:ty))?,
                compile(quote!($__rg_meta:meta))?,
                compile(quote!($__rg_key:ident $(. $__rg_part:ident)+))?,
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
        for pattern in &self.patterns {
            let mut record = pattern.record();
            record.fields.insert(HEAD_CAPTURE.into(), Vec::new());
            alternatives.push(record);
        }
        Ok(Shape::List(Box::new(Shape::Record(alternatives))))
    }

    pub(super) fn select(&self, doc: &Document<'_>, mut tokens: TopSubtree) -> Result<Value> {
        let mut matches = Selection::complete(Vec::new());
        while !tokens.iter().is_empty() {
            if let Some(EntryMatch {
                mut captures,
                remaining,
            }) = EntryPattern::match_prefix(&self.patterns, doc, &tokens)?
            {
                // Literal keys have no matcher variable. Keep their first written token
                // so a rule can document exactly this occurrence of e.g. `durability`.
                let mut iter = tokens.iter();
                let start = iter.savepoint();
                iter.next();
                captures.insert(
                    HEAD_CAPTURE.into(),
                    Value::from(TopSubtree::from_token_trees(
                        TtDelimiter::invisible_spanned(doc.call.site),
                        iter.from_savepoint(start),
                    )),
                );
                if let Some(name) = &self.capture {
                    return Ok(captures
                        .remove(name)
                        .expect("capture checked at compile time"));
                }
                matches.items.push(Value::Record(captures.into()));
                tokens = remaining;
            } else if let Some(skipped) = EntryPattern::match_prefix(&self.skip, doc, &tokens)? {
                tokens = skipped.remaining;
            } else {
                // In `@custom, skip` the matcher cannot establish where the first entry ends.
                doc.call.incomplete.set(true);
                matches.complete = false;
                break;
            }
        }
        Ok(match &self.capture {
            None => Value::from(matches),
            Some(_) if matches.complete => Value::from(doc.call.empty()),
            Some(_) => Value::Unknown,
        })
    }
}
