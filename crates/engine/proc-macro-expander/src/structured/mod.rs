//! Templates that select tokens from matcher captures or a written Rust item.
//!
//! Consider a derive on `enum Error { Io(#[from] std::io::Error) }`. In an arm
//! that binds the enum as `$d:struct_or_enum`, `for f in d.all_fields` visits the
//! field of `Io`. The clause `let [_] = f.attrs(#[from])` checks for the marker.
//! The template can then copy `${f.ty}` into a generated `From<std::io::Error>` impl.

use std::collections::BTreeMap;

use anyhow::Result;
use proc_macro2::TokenStream;
use rg_macro_expand::ExpanderRule;
use rg_syntax::{AstNode as _, ast};
use rg_tt::TopSubtree;
use syn::parse::ParseStream;

pub(crate) use self::view::Document;
use self::{
    capture::{CapturePattern, Matcher},
    choice::Choice,
    scope::{Scope, Shape},
    template::{RenderMode, Template},
    value::Value,
    view::NodeKind,
};
use crate::{
    AttributeEffect, ExpanderInput,
    descriptions::DescriptionNames,
    language::{Arm, ArmOutputKind, RuleContext},
    tokens,
};

mod block;
mod capture;
mod choice;
mod clauses;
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

/// The kind of item a structured arm accepts. For example, `$s:named_struct`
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
pub(crate) struct StructuredOutput {
    choice: Choice<(ArmOutputKind, Template)>,
    // Keep the original spelling only until we have checked both templates.
    direct: Option<TokenStream>,
}

impl StructuredOutput {
    pub(crate) fn compile(
        kind: ArmOutputKind,
        output: TokenStream,
        context: RuleContext<'_>,
    ) -> Result<Self> {
        let template = Template::compile(output.clone(), context)?;
        Ok(Self {
            choice: Choice::One((kind, template)),
            // The original tokens still contain names like $op. Only the
            // compiled template has substituted the export's identifiers.
            direct: (!context.has_parameters()).then_some(output),
        })
    }

    pub(crate) fn parse(
        input: ParseStream<'_>,
        context: RuleContext<'_>,
        result: impl Fn(ParseStream<'_>) -> syn::Result<(AttributeEffect, TokenStream)>,
    ) -> syn::Result<Self> {
        let choice = Choice::parse(input, context, |branch| {
            let (effect, tokens) = result(branch)?;
            let template = Template::compile(tokens, context).map_err(|e| branch.error(e))?;
            Ok((ArmOutputKind::Attribute(effect), template))
        })?;
        Ok(Self {
            choice,
            direct: None,
        })
    }
}

pub(super) struct Rendered {
    pub(super) kind: ArmOutputKind,
    pub(super) output: TopSubtree,
    pub(super) reads: TopSubtree,
    pub(super) incomplete: bool,
}

/// Templates can inspect ordinary Rust captures, a parsed owner, or both.
/// Only the owner path needs the syntax tree and its source map.
#[derive(Debug)]
pub(crate) struct StructuredArm {
    owner: Option<(String, OwnerShape)>,
    pattern: Option<CapturePattern>,
    output: Choice<(ArmOutputKind, Template)>,
    reads: Template,
}

impl StructuredArm {
    pub(super) fn compile(
        owner: Option<(String, OwnerShape)>,
        pattern: Option<TokenStream>,
        mut output: StructuredOutput,
        reads: TokenStream,
        context: RuleContext<'_>,
        descriptions: &DescriptionNames,
    ) -> Result<Arm> {
        let span = context.span;
        let mut scope = Scope::default();
        let pattern = pattern.map(Matcher::parse).transpose()?;
        if let Some(pattern) = &pattern {
            let fields = pattern.fields.clone();
            if let Some((name, _)) = &owner {
                anyhow::ensure!(
                    !fields.contains_key(name),
                    "duplicate matcher capture {name}"
                );
            }
            scope.bind_pattern(fields);
        }
        if let Some((name, shape)) = &owner {
            scope.bind(name, Shape::Node(NodeKind::owner(*shape)));
        }
        output
            .choice
            .check(&mut scope, |(_, template), scope| template.check(scope))?;
        let mut read_template = Template::parse(reads.clone(), context, Some(descriptions))?;
        read_template.check(&mut scope)?;

        // Both templates have been checked against the same pattern. Only
        // ordinary Rust operations can be handed back to the transcriber.
        if owner.is_none()
            && let Some(pattern) = &pattern
            && !pattern.has_tail
            && let Choice::One((kind, template)) = &output.choice
            && template.direct()
            && read_template.direct()
            && let Some(tokens) = output.direct
        {
            let both = tokens::token_tree(quote::quote!({#tokens} {#reads}), span)?;
            return Ok(Arm::Rust {
                kind: *kind,
                rule: ExpanderRule::compile(
                    &tokens::token_tree(pattern.pattern.clone(), span)?,
                    &both,
                )?,
            });
        }
        let pattern = pattern.map(|pattern| pattern.compile(span)).transpose()?;
        Ok(Arm::Structured(Box::new(Self {
            owner,
            pattern,
            output: output.choice,
            reads: read_template,
        })))
    }

    pub(super) fn expand(
        &self,
        input: &ExpanderInput<'_>,
        tokens: &TopSubtree,
        doc: &Document<'_>,
    ) -> Result<Option<Rendered>> {
        let mut bindings = Bindings::default();
        if let Some(pattern) = &self.pattern {
            // For an attribute with a parsed owner only the arguments go
            // through the Rust matcher. An ordinary arm matches both parts.
            let subject = match (&self.owner, input) {
                (Some(_), ExpanderInput::Attribute { arguments, .. }) => *arguments,
                _ => tokens,
            };
            let Some(captures) = pattern.captures(subject, doc)? else {
                return Ok(None);
            };
            bindings.values = captures;
        }

        if let Some((name, shape)) = &self.owner {
            let owner = match input {
                ExpanderInput::Derive(owner) | ExpanderInput::Attribute { owner, .. } => owner,
                ExpanderInput::Function(_) => anyhow::bail!("expected item"),
            };
            let item = doc.owner(owner)?;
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
            incomplete: doc.call.incomplete.get(),
        }))
    }
}
