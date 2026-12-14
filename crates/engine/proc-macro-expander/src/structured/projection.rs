//! The paths a structured rule uses to get from a capture to part of its input.

use anyhow::{Context as _, Result};
use proc_macro2::{Delimiter as ProcDelimiter, TokenStream};
use quote::quote;
use rg_macro_expand::ExpanderRule;
use rg_syntax::ast;
use rg_tt::{Span, TopSubtree};
use syn::{
    Ident, Token,
    parse::{ParseStream, Parser as _},
    token::Paren,
};

use super::{
    Bindings, CapturePattern, Captures, Document, Selection, Value,
    entries::EntrySelector,
    scope::{Fields, Record, Scope, Shape},
    view::{NodeKind, Property},
};
use crate::{
    language::{RuleLocation, group, word},
    tokens,
};

#[derive(Debug)]
enum Step {
    Entries(EntrySelector),
    Field(String, RuleLocation),
    Property(Property),
    Attributes(AttributeSelector),
}

/// A path starting at a bound value. For a field bound as `f`, `f.ty` selects
/// its Rust type. `f.options(serde, (with = $p:literal))` selects a row for each
/// matching `with` option, with `p` bound to the literal.
#[derive(Debug)]
pub(super) struct Projection {
    root: String,
    location: RuleLocation,
    steps: Vec<Step>,
}

impl Projection {
    pub(super) fn binding(root: Ident) -> Self {
        Self {
            location: RuleLocation::new(root.span()),
            root: root.to_string(),
            steps: Vec::new(),
        }
    }

    pub(super) fn parse_stream(tokens: TokenStream, span: Span) -> Result<Self> {
        Ok((|input: ParseStream| Self::parse(input, span)).parse2(tokens)?)
    }

    pub(super) fn parse(input: ParseStream<'_>, span: Span) -> syn::Result<Self> {
        let mut projection = Self::binding(input.call(syn::ext::IdentExt::parse_any)?);
        while input.peek(Token![.]) {
            input.parse::<Token![.]>()?;
            let location = RuleLocation::new(input.span());
            let name = word(input)?;
            let step = if input.peek(Paren) {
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
                Step::Field(name, location)
            };
            projection.steps.push(step);
        }
        Ok(projection)
    }

    pub(super) fn narrow(&self, scope: &mut Scope, pattern: &CapturePattern) {
        if let [Step::Field(key, _)] = self.steps.as_slice()
            && key == "head"
            && let Some(literal) = &pattern.literal
        {
            scope.narrow_head(&self.root, literal);
        }
    }

    pub(super) fn check(&mut self, scope: &mut Scope) -> Result<Shape> {
        let mut shape = scope.resolve(&self.root, None).context(self.location)?;
        for step in &mut self.steps {
            shape = match step {
                Step::Field(key, location) => {
                    if let Shape::Record(fields) = &shape {
                        scope.field(&self.root, key, fields).context(*location)?;
                        Shape::Tokens
                    } else {
                        let (property, result) =
                            Property::resolve(&shape, key).context(*location)?;
                        *step = Step::Property(property);
                        result
                    }
                }
                Step::Property(_) => unreachable!("projection checked twice"),
                Step::Entries(selector) => {
                    shape.require_tokens()?;
                    selector.shape()?
                }
                Step::Attributes(selector) => {
                    anyhow::ensure!(
                        matches!(
                            shape,
                            Shape::Node(NodeKind::Syntax(_) | NodeKind::Struct { .. })
                        ),
                        "attribute selection needs a declaration"
                    );
                    let fields = match selector {
                        AttributeSelector::Named(_) => Fields::new(),
                        AttributeSelector::Matching(pattern) => pattern.fields(),
                        AttributeSelector::Options(selector) => selector.pattern.fields(),
                    };
                    Shape::List(Box::new(Shape::Record(vec![Record { head: None, fields }])))
                }
            };
        }
        Ok(shape)
    }

    pub(super) fn get(&self, doc: &Document<'_>, bindings: &Bindings) -> Result<Value> {
        let mut value = bindings
            .values
            .get(&self.root)
            .with_context(|| format!("unknown expander binding {}", self.root))?
            .clone();
        for step in &self.steps {
            doc.call.spend(1)?;
            if matches!(value, Value::Unknown) {
                break;
            }
            value = match step {
                Step::Property(property) => property.get(doc, &value)?,
                Step::Field(key, at) => {
                    let Value::Record(record) = value else {
                        anyhow::bail!("expected selector record")
                    };
                    record
                        .get(key)
                        .cloned()
                        .with_context(|| format!("missing match capture {key}"))
                        .context(*at)?
                }
                Step::Entries(selector) => match value.tokens(doc)? {
                    Some(tokens) => selector.select(doc, tokens)?,
                    None => Value::Unknown,
                },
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
        let metas = doc.metas(node)?;
        let mut complete = metas.complete;
        for meta in metas.items {
            match self {
                Self::Named(key) if meta.simple_name().as_deref() == Some(key.as_str()) => {
                    matches.push(Value::Record(Captures::new().into()));
                }
                Self::Matching(pattern) => {
                    if let Some(row) = pattern.captures(&doc.attribute_tokens(&meta)?, doc)? {
                        matches.push(Value::Record(row.into()));
                    }
                }
                Self::Options(options)
                    if meta.simple_name().as_deref() == Some(options.attribute.as_str()) =>
                {
                    if let ast::Meta::TokenTreeMeta(meta) = meta {
                        let list = meta.token_tree().context("missing option list")?;
                        complete &= options.collect(doc, doc.option_tokens(&list), &mut matches)?;
                    }
                }
                _ => {}
            }
        }
        Ok(Value::from(Selection {
            items: matches,
            complete,
        }))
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
            while !args.peek(Paren) {
                let key = args.parse::<Ident>()?;
                children.push(
                    CapturePattern::compile(quote!(#key ($contents:tokens)), span)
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
    ) -> Result<bool> {
        let mut complete = true;
        let mut lists = vec![input];
        for child in &self.children {
            let mut nested = Vec::new();
            complete &= self.for_each_entry(doc, lists, |entry| {
                if let Some(mut row) = child.captures(&entry, doc)? {
                    nested.push(
                        row.remove("contents")
                            .context("missing nested option contents")?
                            .tokens(doc)?
                            .expect("captured option contents"),
                    );
                }
                Ok(())
            })?;
            lists = nested;
        }
        complete &= self.for_each_entry(doc, lists, |entry| {
            if let Some(row) = self.pattern.captures(&entry, doc)? {
                matches.push(Value::Record(row.into()));
            }
            Ok(())
        })?;
        Ok(complete)
    }

    fn for_each_entry(
        &self,
        doc: &Document<'_>,
        lists: Vec<TopSubtree>,
        mut visit: impl FnMut(TopSubtree) -> Result<()>,
    ) -> Result<bool> {
        let mut complete = true;
        for list in lists {
            doc.call.spend(list.view().token_trees().len())?;
            let Some(entries) = self.split.expand(&list, doc.call.site, &doc.call.work)? else {
                complete = false;
                doc.call.incomplete.set(true);
                continue;
            };
            let mut entries = entries.iter();
            while !entries.is_empty() {
                visit(tokens::take_group(&mut entries)?)?;
            }
        }
        Ok(complete)
    }
}
