//! The paths a structured rule uses to get from a capture to part of its input.

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter as ProcDelimiter, TokenStream};
use quote::quote;
use rg_macro_expand::ExpanderRule;
use rg_syntax::ast;
use rg_tt::{Span, TopSubtree};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
};

use super::{
    Bindings, CapturePattern, Selection,
    entries::EntrySelector,
    view::{Document, Value},
};
use crate::{
    language::{group, word},
    tokens,
};

#[derive(Debug)]
enum Step {
    Entries(EntrySelector),
    Property(String),
    Attributes(AttributeSelector),
}

/// A path starting at a bound value. For a field bound as `f`, `f.ty` selects
/// its Rust type. `f.options(serde, (with = $p:literal))` selects a row for each
/// matching `with` option, with `p` bound to the literal.
#[derive(Debug)]
pub(super) struct Projection {
    root: String,
    steps: Vec<Step>,
}

impl Projection {
    pub(super) fn binding(root: String) -> Self {
        Self {
            root,
            steps: Vec::new(),
        }
    }

    pub(super) fn parse_stream(tokens: TokenStream, span: Span) -> Result<Self> {
        Ok((|input: ParseStream| Self::parse(input, span)).parse2(tokens)?)
    }

    pub(super) fn parse(input: ParseStream<'_>, span: Span) -> syn::Result<Self> {
        let mut projection = Self::binding(word(input)?);
        while input.peek(Token![.]) {
            input.parse::<Token![.]>()?;
            let name = word(input)?;
            let step = if input.peek(syn::token::Paren) {
                let args = group(input, ProcDelimiter::Parenthesis)?;
                match name.as_str() {
                    "entries" | "entry" => Step::Entries(
                        EntrySelector::parse(args, name == "entry", span)
                            .map_err(|e| input.error(e))?,
                    ),
                    "attrs" => {
                        if let Ok(name) = word.parse2(args.clone()) {
                            Step::Attributes(AttributeSelector::Named(name))
                        } else {
                            Step::Attributes(AttributeSelector::Matching(
                                CapturePattern::compile(args, span).map_err(|e| input.error(e))?,
                            ))
                        }
                    }
                    "options" => Step::Attributes(AttributeSelector::Options(
                        OptionSelector::parse(args, span).map_err(|e| input.error(e))?,
                    )),
                    _ => return Err(input.error("unknown expander selector")),
                }
            } else {
                Step::Property(name)
            };
            projection.steps.push(step);
        }
        Ok(projection)
    }

    pub(super) fn get(&self, doc: &Document<'_>, bindings: &Bindings) -> Result<Value> {
        let mut value = bindings
            .get(&self.root)
            .with_context(|| format!("unknown expander binding {}", self.root))?
            .clone();
        for step in &self.steps {
            doc.spend(1)?;
            if matches!(value, Value::Unknown) {
                break;
            }
            value = match step {
                Step::Property(name) => value.property(doc, name)?,
                Step::Entries(selector) => selector.select(doc, value.tokens(doc)?)?,
                Step::Attributes(selector) => selector.select(doc, &value)?,
            };
        }
        Ok(value)
    }
}

/// An attribute lookup on one declaration. A name such as `from` tests for the
/// attribute's presence. A pattern such as `#[input($opts:tt)]` also binds tokens.
#[derive(Debug)]
enum AttributeSelector {
    Named(String),
    Matching(CapturePattern),
    Options(OptionSelector),
}

impl AttributeSelector {
    fn select(&self, doc: &Document<'_>, value: &Value) -> Result<Value> {
        let Value::Node(node) = value else {
            anyhow::bail!("attribute selection needs a declaration")
        };
        let mut matches = Vec::new();
        for meta in doc.metas(node)? {
            match self {
                Self::Named(key) if meta.simple_name().as_deref() == Some(key.as_str()) => {
                    matches.push(Value::Record(Bindings::new()));
                }
                Self::Matching(pattern) => {
                    if let Some(row) = pattern.captures(&doc.attribute_tokens(&meta)?, doc.site)? {
                        matches.push(Value::Record(row));
                    }
                }
                Self::Options(options)
                    if meta.simple_name().as_deref() == Some(options.attribute.as_str()) =>
                {
                    if let ast::Meta::TokenTreeMeta(meta) = meta {
                        let list = meta.token_tree().context("missing option list")?;
                        options.collect(doc, doc.option_tokens(&list), &mut matches)?;
                    }
                }
                _ => {}
            }
        }
        Ok(Value::List(Selection::complete(matches)))
    }
}

/// A lookup inside a named attribute. Given `#[serde(rename = "x", with = "codec")]`,
/// the selector can match the `with` entry and capture `"codec"`. Each level of
/// nested options is parsed as a comma-separated list of Rust attribute arguments.
#[derive(Debug)]
struct OptionSelector {
    attribute: String,
    children: Vec<CapturePattern>,
    split: ExpanderRule,
    pattern: CapturePattern,
}

impl OptionSelector {
    fn parse(stream: TokenStream, span: Span) -> Result<Self> {
        let (attribute, children, pattern) = (|args: ParseStream| {
            let attribute = word(args)?;
            args.parse::<Token![,]>()?;
            let mut children = Vec::new();
            while !args.peek(syn::token::Paren) {
                let key = args.parse::<syn::Ident>()?;
                children.push(
                    CapturePattern::compile(quote!(#key ($($contents:tt)*)), span)
                        .map_err(|e| args.error(e))?,
                );
                args.parse::<Token![,]>()?;
            }
            Ok((
                attribute,
                children,
                group(args, ProcDelimiter::Parenthesis)?,
            ))
        })
        .parse2(stream)?;
        let pattern = CapturePattern::compile(pattern, span)?;
        let split = ExpanderRule::compile(
            &tokens::token_tree(quote!($($entry:meta),* $(,)?), span)?,
            &tokens::token_tree(quote!($({$entry})*), span)?,
        )?;
        Ok(Self {
            attribute,
            children,
            split,
            pattern,
        })
    }

    /// In `options(clap, group, (name = $value:literal))`, descend into each
    /// `group(...)` first. Only its entries are tested against the final pattern.
    fn collect(
        &self,
        doc: &Document<'_>,
        input: TopSubtree,
        matches: &mut Vec<Value>,
    ) -> Result<()> {
        let mut lists = vec![input];
        for child in &self.children {
            let mut nested = Vec::new();
            self.for_each_entry(doc, lists, |entry| {
                if let Some(mut row) = child.captures(&entry, doc.site)? {
                    nested.push(
                        row.remove("contents")
                            .context("missing nested option contents")?
                            .tokens(doc)?,
                    );
                }
                Ok(())
            })?;
            lists = nested;
        }
        self.for_each_entry(doc, lists, |entry| {
            if let Some(row) = self.pattern.captures(&entry, doc.site)? {
                matches.push(Value::Record(row));
            }
            Ok(())
        })
    }

    fn for_each_entry(
        &self,
        doc: &Document<'_>,
        lists: Vec<TopSubtree>,
        mut visit: impl FnMut(TopSubtree) -> Result<()>,
    ) -> Result<()> {
        for list in lists {
            doc.spend(list.view().token_trees().len())?;
            let entries = self
                .split
                .expand(&list, doc.site)?
                .context("malformed option list")?;
            let mut entries = entries.iter();
            while !entries.is_empty() {
                visit(tokens::take_group(&mut entries)?)?;
            }
        }
        Ok(())
    }
}
