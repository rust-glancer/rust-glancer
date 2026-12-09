//! Expander rules that inspect the structure of an annotated Rust item.
//!
//! Consider a derive on `enum Error { Io(#[from] std::io::Error) }`. In an arm
//! that binds the enum as `$d:struct_or_enum`, `for f in d.all_fields` visits the
//! field of `Io`. The clause `let [_] = f.attrs(#[from])` checks for the marker.
//! The template can then copy `${f.ty}` into a generated `From<std::io::Error>` impl.

use std::collections::BTreeMap;

use anyhow::{Context as _, Result};
use proc_macro2::{TokenStream, TokenTree};
use quote::quote;
use rg_cfg_eval::CfgEvaluator;
use rg_macro_expand::{ExpanderRule, ExpansionParseKind, ExpansionSyntax};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasModuleItem as _},
};
use rg_tt::{Span, TopSubtree};

use self::{
    template::{RenderMode, Template},
    view::{Document, Value},
};
use crate::{ExpanderInput, tokens};

mod block;
mod entries;
mod projection;
mod template;
mod view;

type Bindings = BTreeMap<String, Value>;

enum SelectionDecision {
    Yes,
    No,
    Unknown,
}

/// The matches found so far and whether the scan reached the end. If it stopped
/// after finding one `skip`, `when any` can use that match. A clause that requires
/// *exactly* one `skip` still needs to know what came after it.
#[derive(Clone)]
struct Selection<T> {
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
            | (Self::StructOrEnum, ast::Item::Struct(_) | ast::Item::Enum(_))
            | (Self::Enum, ast::Item::Enum(_)) => true,
            (Self::NamedStruct, ast::Item::Struct(item)) => {
                matches!(item.field_list(), Some(ast::FieldList::RecordFieldList(_)))
            }
            (Self::TupleStruct, ast::Item::Struct(item)) => {
                matches!(item.field_list(), Some(ast::FieldList::TupleFieldList(_)))
            }
            (Self::UnitStruct, ast::Item::Struct(item)) => item.field_list().is_none(),
            _ => false,
        }
    }
}

/// A compiled arm whose main capture is a parsed Rust item. Attribute arguments
/// can introduce more captures. Both the generated Rust and the `reads` template
/// use those bindings.
#[derive(Debug)]
pub(crate) struct StructuredArm {
    pub(super) defining_crate: Option<(u32, u32)>,
    binding: String,
    shape: OwnerShape,
    args: Option<CapturePattern>,
    output: Template,
    reads: Template,
    pub(super) forwards_owner: bool,
}

impl StructuredArm {
    pub(super) fn compile(
        binding: String,
        shape: OwnerShape,
        args: Option<TokenStream>,
        output: TokenStream,
        reads: TokenStream,
        span: Span,
        forwards_owner: bool,
    ) -> Result<Self> {
        Ok(Self {
            defining_crate: None,
            binding,
            shape,
            forwards_owner,
            args: args.map(|a| CapturePattern::compile(a, span)).transpose()?,
            output: Template::compile(output, span)?,
            reads: Template::compile(reads, span)?,
        })
    }

    pub(super) fn expand(
        &self,
        input: &ExpanderInput<'_>,
        site: Span,
        cfg: Option<CfgEvaluator<'_>>,
    ) -> Result<Option<(TopSubtree, TopSubtree)>> {
        let (owner, arguments) = match *input {
            ExpanderInput::Derive(owner) => (owner, None),
            ExpanderInput::Attribute { arguments, owner } => (owner, Some(arguments)),
            ExpanderInput::Function(_) => anyhow::bail!("expected item"),
        };
        let mut bindings = match (&self.args, arguments) {
            (Some(pattern), Some(args)) => match pattern.captures(args, site)? {
                Some(bindings) => bindings,
                None => return Ok(None),
            },
            _ => Bindings::new(),
        };
        let (parse, origins) = ExpansionSyntax::parse_token_tree(owner, ExpansionParseKind::Items);
        anyhow::ensure!(
            parse.parse_errors().is_empty(),
            "incomplete expander owner: {:?}",
            parse.parse_errors()
        );
        let items =
            ast::MacroItems::cast(parse.syntax_node()).context("expected expander owner")?;
        let Some(item) = items.items().next() else {
            return Ok(None);
        };
        if !self.shape.matches(&item) {
            return Ok(None);
        }
        bindings.insert(self.binding.clone(), Value::Node(item.syntax().clone()));
        let doc = Document::new(site, &origins, cfg, self.defining_crate);
        Ok(Some((
            self.output.render(&doc, &bindings, RenderMode::Tokens)?,
            self.reads.render(&doc, &bindings, RenderMode::Reads)?,
        )))
    }
}

/// A macro matcher whose captures become bindings in a structured template.
/// For example, matching `with = $p:literal` against `with = "codec"` binds
/// `p` to the string literal, including its location in the caller's file.
#[derive(Debug)]
pub(super) struct CapturePattern {
    rule: ExpanderRule,
    names: Vec<String>,
}

impl CapturePattern {
    fn compile(pattern: TokenStream, span: Span) -> Result<Self> {
        fn captures(
            stream: TokenStream,
            depth: usize,
            names: &mut Vec<String>,
            output: &mut TokenStream,
        ) -> Result<()> {
            let mut tokens = stream.into_iter().peekable();
            while let Some(token) = tokens.next() {
                match token {
                    TokenTree::Punct(punct) if punct.as_char() == '$' => match tokens.next() {
                        Some(TokenTree::Ident(name)) => {
                            anyhow::ensure!(
                                !names.contains(&name.to_string()),
                                "duplicate matcher capture {name}"
                            );
                            names.push(name.to_string());
                            let mut captured = quote!($ #name);
                            for _ in 0..depth {
                                captured = quote!($(#captured)*);
                            }
                            output.extend(quote!({#captured}));
                        }
                        Some(TokenTree::Group(g)) => {
                            captures(g.stream(), depth + 1, names, output)?
                        }
                        _ => anyhow::bail!("invalid matcher capture"),
                    },
                    TokenTree::Group(g) => captures(g.stream(), depth, names, output)?,
                    _ => {}
                }
            }
            Ok(())
        }
        // Give the matcher an output group for each capture. After a match we can
        // pair those groups with their names, even when a capture contains many tokens.
        let mut names = Vec::new();
        let mut output = TokenStream::new();
        captures(pattern.clone(), 0, &mut names, &mut output)?;
        let rule = ExpanderRule::compile(
            &tokens::token_tree(pattern, span)?,
            &tokens::token_tree(output, span)?,
        )?;
        Ok(Self { rule, names })
    }

    fn captures(&self, tokens: &TopSubtree, site: Span) -> Result<Option<Bindings>> {
        let Some(result) = self.rule.expand(tokens, site)? else {
            return Ok(None);
        };
        let mut groups = result.iter();
        let mut bindings = Bindings::new();
        for name in &self.names {
            bindings.insert(name.clone(), Value::from(tokens::take_group(&mut groups)?));
        }
        Ok(Some(bindings))
    }
}
