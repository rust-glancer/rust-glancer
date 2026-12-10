//! Repetition and conditions inside a structured template.

use anyhow::Result;
use proc_macro2::{Delimiter as ProcDelimiter, TokenStream};
use rg_tt::{Span, TopSubtree, tt::TopSubtreeBuilder};
use syn::{
    Token,
    parse::{ParseStream, Parser as _},
    token::{Brace, Bracket},
};

use super::{
    Bindings, CapturePattern, Selection, SelectionDecision,
    projection::Projection,
    template::{RenderMode, Template},
    view::{Document, Value},
};
use crate::{
    language::{group, word},
    tokens,
};

mod kw {
    syn::custom_keyword!(sep);
}

#[derive(Debug)]
enum Clause {
    For(String, Projection),
    List(Vec<String>, Projection),
    Match(String, Projection, Vec<(Option<CapturePattern>, Template)>),
    When {
        condition: MatchCondition,
        clauses: Vec<Clause>,
    },
}

#[derive(Debug)]
enum MatchCondition {
    Any,
    None,
}

/// A `${...}` block whose clauses decide how often to emit its body and which
/// values to use each time. For example, `for f in s.fields sep(,) { ${f.ty} }`
/// can turn the fields of a struct into a comma-separated list of their types.
#[derive(Debug)]
pub(super) struct Block {
    clauses: Vec<Clause>,
    separator: TopSubtree,
    body: Template,
}

impl Block {
    pub(super) fn parse(tokens: TokenStream, span: Span) -> Result<Self> {
        Ok((|input: ParseStream| {
            let clauses = Self::parse_clauses(input, span)?;
            let separator = if input.peek(kw::sep) {
                input.parse::<kw::sep>()?;
                group(input, ProcDelimiter::Parenthesis)?
            } else {
                TokenStream::new()
            };
            let body = Template::compile(group(input, ProcDelimiter::Brace)?, span)
                .map_err(|e| input.error(e))?;
            let separator = tokens::token_tree(separator, span).map_err(|e| input.error(e))?;
            Ok(Self {
                clauses,
                separator,
                body,
            })
        })
        .parse2(tokens)?)
    }

    fn parse_clauses(input: ParseStream<'_>, span: Span) -> syn::Result<Vec<Clause>> {
        let mut clauses = Vec::new();
        while !input.is_empty() && !input.peek(Brace) && !input.peek(kw::sep) {
            clauses.push(match word(input)?.as_str() {
                "for" => {
                    let name = word(input)?;
                    input.parse::<Token![in]>()?;
                    Clause::For(name, Projection::parse(input, span)?)
                }
                "let" if input.peek(Bracket) => {
                    let names = (|list: ParseStream| {
                        let mut names = Vec::new();
                        while !list.is_empty() {
                            names.push(if list.peek(Token![_]) {
                                list.parse::<Token![_]>()?;
                                "_".into()
                            } else {
                                word(list)?
                            });
                            if !list.is_empty() {
                                list.parse::<Token![,]>()?;
                            }
                        }
                        Ok(names)
                    })
                    .parse2(group(input, ProcDelimiter::Bracket)?)?;
                    input.parse::<Token![=]>()?;
                    Clause::List(names, Projection::parse(input, span)?)
                }
                "let" => {
                    let name = word(input)?;
                    input.parse::<Token![=]>()?;
                    input.parse::<Token![match]>()?;
                    let projection = Projection::parse(input, span)?;
                    let arms = (|arms: ParseStream| {
                        let mut patterns = Vec::new();
                        let mut saw_default = false;
                        while !arms.is_empty() {
                            if saw_default {
                                return Err(arms.error("default arm must be last"));
                            }
                            let pattern = if arms.peek(Token![_]) {
                                arms.parse::<Token![_]>()?;
                                saw_default = true;
                                None
                            } else {
                                Some(
                                    CapturePattern::compile(
                                        group(arms, ProcDelimiter::Parenthesis)?,
                                        span,
                                    )
                                    .map_err(|e| arms.error(e))?,
                                )
                            };
                            arms.parse::<Token![=>]>()?;
                            let value = Template::compile(group(arms, ProcDelimiter::Brace)?, span)
                                .map_err(|e| arms.error(e))?;
                            arms.parse::<Token![;]>()?;
                            patterns.push((pattern, value));
                        }
                        if !saw_default {
                            return Err(arms.error("expected a final default arm"));
                        }
                        Ok(patterns)
                    })
                    .parse2(group(input, ProcDelimiter::Brace)?)?;
                    Clause::Match(name, projection, arms)
                }
                "when" => {
                    let condition = match word(input)?.as_str() {
                        "any" => MatchCondition::Any,
                        "none" => MatchCondition::None,
                        _ => return Err(input.error("expected any or none")),
                    };
                    let clauses = (|i: ParseStream| Self::parse_clauses(i, span))
                        .parse2(group(input, ProcDelimiter::Brace)?)?;
                    if clauses.is_empty() {
                        return Err(input.error("empty selection"));
                    }
                    Clause::When { condition, clauses }
                }
                _ => return Err(input.error("unknown template clause")),
            });
        }
        Ok(clauses)
    }

    /// Each row holds the bindings for one copy of the block body. For example,
    /// `for field in item.fields` gives each field its own row. A later `let` or
    /// `when` tests each row with that field still bound.
    fn rows(
        doc: &Document<'_>,
        clauses: &[Clause],
        initial: &Bindings,
    ) -> Result<Selection<Bindings>> {
        let mut rows = Selection::complete(vec![initial.clone()]);
        for clause in clauses {
            let mut next = Vec::new();
            for mut row in rows.items {
                doc.spend(1)?;
                match clause {
                    Clause::For(name, selection) => {
                        let values = selection.get(doc, &row)?.list()?;
                        rows.complete &= values.complete;
                        for value in values.items {
                            doc.spend(row.len() + 1)?;
                            let mut child = row.clone();
                            child.insert(name.clone(), value);
                            next.push(child);
                        }
                    }
                    Clause::List(names, selection) => {
                        let values = selection.get(doc, &row)?.list()?;
                        match values.matches_count(names.len()) {
                            SelectionDecision::Yes => {
                                for (name, value) in names.iter().zip(values.items) {
                                    if name != "_" {
                                        row.insert(name.clone(), value);
                                    }
                                }
                                next.push(row);
                            }
                            SelectionDecision::No => {}
                            SelectionDecision::Unknown => rows.complete = false,
                        }
                    }
                    Clause::Match(name, projection, arms) => {
                        let subject = projection.get(doc, &row)?;
                        if matches!(subject, Value::Unknown) {
                            rows.complete = false;
                            continue;
                        }
                        let subject = subject.tokens(doc)?;
                        for (pattern, value) in arms {
                            let mut local = row.clone();
                            if let Some(pat) = pattern {
                                let Some(captures) = pat.captures(&subject, doc.site)? else {
                                    continue;
                                };
                                local.extend(captures);
                            }
                            row.insert(
                                name.clone(),
                                Value::from(value.render(doc, &local, RenderMode::Tokens)?),
                            );
                            next.push(row);
                            break;
                        }
                    }
                    Clause::When { condition, clauses } => {
                        let witnesses = Self::rows(doc, clauses, &row)?;
                        match (condition, witnesses.has_match()) {
                            (MatchCondition::Any, SelectionDecision::Yes)
                            | (MatchCondition::None, SelectionDecision::No) => next.push(row),
                            (_, SelectionDecision::Unknown) => rows.complete = false,
                            _ => {}
                        }
                    }
                }
            }
            rows.items = next;
        }
        Ok(rows)
    }

    pub(super) fn append(
        &self,
        doc: &Document<'_>,
        bindings: &Bindings,
        output: &mut TopSubtreeBuilder,
        mode: RenderMode,
    ) -> Result<()> {
        let mut emitted = false;
        let rows = Self::rows(doc, &self.clauses, bindings)?;
        // An incomplete loop could silently shorten a generated parameter list.
        // Individual reads can still describe the arguments the loop did recognize.
        anyhow::ensure!(
            rows.complete || mode == RenderMode::Reads,
            "required option scan is incomplete"
        );
        for row in rows.items {
            let value = self.body.render(doc, &row, mode)?;
            if !value.iter().is_empty() {
                if emitted {
                    doc.append(output, &self.separator)?;
                }
                doc.append(output, &value)?;
                emitted = true;
            }
        }
        Ok(())
    }
}
