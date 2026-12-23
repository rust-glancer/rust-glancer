//! Templates that select tokens from matcher captures or a written Rust item.
//!
//! Consider a derive on `enum Error { Io(#[from] std::io::Error) }`. In an arm
//! that binds the enum as `$d:struct_or_enum`, `for f in d.all_fields` visits the
//! field of `Io`. The clause `let [_] = f.attrs(#[from])` checks for the marker.
//! The template can then copy `${f.ty}` into a generated `From<std::io::Error>` impl.

use std::collections::BTreeMap;

use anyhow::Result;
use proc_macro2::TokenStream;
use rg_syntax::{AstNode as _, ast};
use rg_tt::TopSubtree;
use syn::parse::ParseStream;

pub(crate) use self::view::Document;
use self::{
    capture::CapturePattern,
    choice::Choice,
    scope::{Scope, Shape},
    template::{RenderMode, Template},
    value::Value,
    view::NodeKind,
};
use crate::{
    AttributeEffect, ExpanderInput,
    descriptions::DescriptionNames,
    language::{ArmOutputKind, RuleContext},
};

mod block;
mod capture;
mod choice;
mod clauses;
mod dependency;
mod entries;
mod name;
mod projection;
mod scope;
mod template;
mod value;
mod view;

type Captures = BTreeMap<String, Value>;

/// One row in a template. A nested block inherits both the visible names
/// and the positions of the matcher repetitions surrounding it.
#[derive(Default)]
struct Bindings {
    values: Captures,
    indices: Vec<usize>,
}

impl Bindings {
    fn fork(&self, doc: &Document<'_>) -> Result<Self> {
        doc.call.spend(1 + self.values.len() + self.indices.len())?;
        Ok(Self {
            values: self.values.clone(),
            indices: self.indices.clone(),
        })
    }
}

enum SelectionDecision {
    Yes,
    No,
    Unknown,
}

/// The matches found so far and whether the scan reached the end. If it stopped
/// after finding one `skip`, `when any` can use that match. A clause that requires
/// *exactly* one `skip` still needs to know what came after it.
#[derive(Clone)]
pub(crate) struct Selection<T> {
    items: Vec<T>,
    complete: bool,
}

impl<T> Selection<T> {
    fn complete(items: Vec<T>) -> Self {
        Self {
            items,
            complete: true,
        }
    }

    fn has_match(&self) -> SelectionDecision {
        if !self.items.is_empty() {
            SelectionDecision::Yes
        } else if self.complete {
            SelectionDecision::No
        } else {
            SelectionDecision::Unknown
        }
    }

    /// An incomplete scan can rule out a count if it already found too many matches.
    fn matches_count(&self, count: usize) -> SelectionDecision {
        if self.items.len() > count {
            SelectionDecision::No
        } else if !self.complete {
            SelectionDecision::Unknown
        } else if self.items.len() == count {
            SelectionDecision::Yes
        } else {
            SelectionDecision::No
        }
    }
}

/// The kind of item an arm accepts. For example, `$s:named_struct`
/// lets its template use field names. A tuple struct can match a different arm.
#[derive(Debug, Clone, Copy)]
pub(crate) enum OwnerShape {
    Function,
    Trait,
    Impl,
    NamedStruct,
    TupleStruct,
    UnitStruct,
    StructOrEnum,
    Enum,
}

impl OwnerShape {
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "fn_item" => Self::Function,
            "trait_item" => Self::Trait,
            "impl_item" => Self::Impl,
            "named_struct" => Self::NamedStruct,
            "tuple_struct" => Self::TupleStruct,
            "unit_struct" => Self::UnitStruct,
            "struct_or_enum" => Self::StructOrEnum,
            "enum_item" => Self::Enum,
            _ => return None,
        })
    }

    fn matches(self, item: &ast::Item) -> bool {
        match (self, item) {
            (Self::Function, ast::Item::Fn(_))
            | (Self::Trait, ast::Item::Trait(_))
            | (Self::Impl, ast::Item::Impl(_))
            | (Self::StructOrEnum, ast::Item::Struct(_) | ast::Item::Enum(_))
            | (Self::Enum, ast::Item::Enum(_)) => true,
            (Self::NamedStruct, ast::Item::Struct(item)) => {
                matches!(item.field_list(), Some(ast::FieldList::RecordFieldList(_)))
            }
            (Self::TupleStruct, ast::Item::Struct(item)) => {
                matches!(item.field_list(), Some(ast::FieldList::TupleFieldList(_)))
            }
            (Self::UnitStruct, ast::Item::Struct(item)) => {
                item.field_list().is_none() && item.semicolon_token().is_some()
            }
            _ => false,
        }
    }
}

/// An attribute can choose the effect on its owner once, before rendering
/// any siblings. Reads belong to the whole arm and use its original bindings.
pub(crate) struct ArmOutput {
    choice: Choice<(ArmOutputKind, Template)>,
}

impl ArmOutput {
    pub(crate) fn template(
        kind: ArmOutputKind,
        output: TokenStream,
        context: RuleContext<'_>,
    ) -> Result<Self> {
        Ok(Self {
            choice: Choice::One((kind, Template::compile(output, context)?)),
        })
    }

    pub(crate) fn attribute(
        input: ParseStream<'_>,
        context: RuleContext<'_>,
        result: impl Fn(ParseStream<'_>) -> syn::Result<(AttributeEffect, TokenStream)>,
    ) -> syn::Result<Self> {
        let choice = Choice::parse(input, context, |branch| {
            let (effect, tokens) = result(branch)?;
            let template = Template::compile(tokens, context).map_err(|e| branch.error(e))?;
            Ok((ArmOutputKind::Attribute(effect), template))
        })?;
        Ok(Self { choice })
    }
}

pub(super) struct Rendered {
    pub(super) kind: ArmOutputKind,
    pub(super) output: TopSubtree,
    pub(super) reads: TopSubtree,
}

/// Templates can inspect ordinary Rust captures, a parsed owner, or both.
/// Only the owner path needs the syntax tree and its source map.
#[derive(Debug)]
pub(crate) struct Arm {
    owner: Option<(String, OwnerShape)>,
    pattern: Option<CapturePattern>,
    output: Choice<(ArmOutputKind, Template)>,
    reads: Template,
}

impl Arm {
    pub(super) fn compile(
        owner: Option<(String, OwnerShape)>,
        pattern: Option<TokenStream>,
        mut output: ArmOutput,
        reads: TokenStream,
        context: RuleContext<'_>,
        descriptions: &DescriptionNames,
    ) -> Result<Self> {
        let mut scope = Scope::default();
        let pattern = pattern
            .map(|tokens| CapturePattern::compile(tokens, context.span))
            .transpose()?;
        if let Some(pattern) = &pattern {
            if let Some((name, _)) = &owner {
                anyhow::ensure!(
                    !pattern.fields.contains_key(name),
                    "duplicate matcher capture {name}"
                );
            }
            pattern.bind(&mut scope);
        }
        if let Some((name, shape)) = &owner {
            scope.bind(name, Shape::Node(NodeKind::owner(*shape)));
        }
        output
            .choice
            .check(&mut scope, |(_, template), scope| template.check(scope))?;
        let mut reads = Template::parse(reads, context, Some(descriptions))?;
        reads.check(&mut scope)?;
        Ok(Self {
            owner,
            pattern,
            output: output.choice,
            reads,
        })
    }

    pub(super) fn expand(&self, doc: &Document<'_>) -> Result<Option<Rendered>> {
        let input = &doc.call.input;
        let mut bindings = Bindings::default();
        if let Some(pattern) = &self.pattern {
            // For an attribute with a parsed owner only the arguments go
            // through the Rust matcher. A token pattern matches both parts.
            let subject = match (&self.owner, input) {
                (Some(_), ExpanderInput::Attribute { arguments, .. }) => *arguments,
                _ => &doc.call.matcher_tokens,
            };
            let Some(captures) = pattern.captures(subject, doc)? else {
                return Ok(None);
            };
            bindings.values = captures;
        }

        if let Some((name, shape)) = &self.owner {
            let item = doc.owner()?;
            if !shape.matches(item) {
                return Ok(None);
            }
            bindings
                .values
                .insert(name.clone(), Value::Node(item.syntax().clone()));
        }
        let selected = self
            .output
            .evaluate(doc, &bindings, |(kind, template), local| {
                Ok(template
                    .render(doc, local, RenderMode::Tokens)?
                    .map(|output| (*kind, output)))
            })?
            .flatten();
        let (kind, output) = selected.unwrap_or_else(|| {
            doc.call.incomplete.set(true);
            let kind = match input {
                ExpanderInput::Attribute { .. } => ArmOutputKind::Attribute(AttributeEffect::Keep),
                ExpanderInput::Derive(_) => ArmOutputKind::Rust,
                ExpanderInput::Function(_) => ArmOutputKind::Unknown,
            };
            (kind, doc.call.empty())
        });
        let reads = self
            .reads
            .render(doc, &bindings, RenderMode::Reads)?
            .unwrap_or_else(|| doc.call.empty());
        Ok(Some(Rendered {
            kind,
            output,
            reads,
        }))
    }
}
