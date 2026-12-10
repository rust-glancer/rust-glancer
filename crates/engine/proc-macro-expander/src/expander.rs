//! Applying compiled rules to the tokens of a macro invocation.

use std::{borrow::Cow, sync::Arc};

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax, expander_limits::within_limits,
};
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, DelimiterKind, TopSubtreeBuilder},
};

use crate::{
    ExpanderBodySyntax, ExpanderDefinition, ExpanderInputRead, ExpanderNote,
    descriptions::DescriptionNames, language::Arm, reads::ParsedReads, tokens,
};

/// The tokens available to a rule at one call. A function-like macro gets the
/// contents of its delimiters, and a derive gets the annotated declaration.
/// An attribute has two inputs. In `#[observe(key)] fn f() {}` they are
/// `key` and the item `fn f() {}`.
pub enum ExpanderInput<'a> {
    Function(&'a TopSubtree),
    Derive(&'a TopSubtree),
    Attribute {
        arguments: &'a TopSubtree,
        owner: &'a TopSubtree,
    },
}

impl<'a> ExpanderInput<'a> {
    fn kind(&self) -> ProcMacroKind {
        match self {
            Self::Function(_) => ProcMacroKind::FunctionLike,
            Self::Derive(_) => ProcMacroKind::Derive,
            Self::Attribute { .. } => ProcMacroKind::Attribute,
        }
    }

    /// The Rust matcher expects one token tree. Grouping an attribute's inputs as
    /// `(arguments)(owner)` gives each part its own place in the pattern.
    fn matcher_tokens(&self, site: Span) -> Result<Cow<'a, TopSubtree>> {
        let tokens = match *self {
            Self::Function(tokens) | Self::Derive(tokens) => Cow::Borrowed(tokens),
            Self::Attribute { arguments, owner } => {
                anyhow::ensure!(
                    within_limits(arguments) && within_limits(owner),
                    "expander input too large"
                );
                let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(site));
                for part in [arguments, owner] {
                    builder.open(DelimiterKind::Parenthesis, site);
                    builder.extend_with_tt(part.view().token_trees());
                    builder.close(site);
                }
                Cow::Owned(builder.build())
            }
        };
        anyhow::ensure!(within_limits(&tokens), "expander input too large");
        Ok(tokens)
    }
}

/// What a matched rule tells the editor about this invocation. Generated Rust goes
/// in `output`. Reads identify input the editor can analyze, and notes attach help
/// to individual tokens in the call.
pub struct ExpanderOutput {
    /// A known expansion may be empty, as when a derive contributes no items.
    /// A function-like rule that returns `unknown` leaves this as `None`.
    pub output: Option<TopSubtree>,
    pub reads: Vec<ExpanderInputRead>,
    pub notes: Vec<ExpanderNote>,
    /// An attribute arm that returns its captured item unchanged can leave the original
    /// declaration in place. This keeps its parameters and body in their written scopes.
    pub forwards_owner: bool,
}

impl ExpanderOutput {
    /// Parse the generated Rust in the position of the call, for example as items
    /// or an expression. The whole output must parse. Generated items must also
    /// be self-contained, so an out-of-line module such as `mod child;` is rejected.
    pub fn syntax(self, kind: ExpansionParseKind) -> Option<ExpansionSyntax> {
        let syntax = ExpansionOrigin::ProcExpander.parse(self.output?, kind)?;
        syntax.parse.parse_errors().is_empty().then_some(syntax)
    }
}

/// The compiled expander for one macro export. It keeps the arms in source order
/// so that each call uses the first arm that matches its input.
#[derive(Debug)]
pub struct ProcExpander {
    kind: ProcMacroKind,
    arms: Vec<Arm>,
    description_names: Arc<DescriptionNames>,
}

impl ProcExpander {
    pub fn compile(definition: &ExpanderDefinition) -> Result<Self> {
        Ok(Self {
            kind: definition.kind,
            arms: Arm::compile_all(definition)?,
            description_names: Arc::clone(&definition.description_names),
        })
    }

    /// Give `$crate` written in a rule the identity of the crate that defines the
    /// macro. A caller may have reached the same macro through a re-export.
    pub fn bind_dollar_crate(&mut self, package: u32, target: u32) {
        for arm in &mut self.arms {
            match arm {
                Arm::Rust { rule, .. } => rule.bind_dollar_crate(package, target),
                Arm::Structured(arm) => arm.defining_crate = Some((package, target)),
            }
        }
    }

    /// Try the arms in order. Reaching the end gives `Ok(None)`. A function-like
    /// arm that returns `unknown` is a match and ends the search. It can still
    /// report reads and notes even though it supplies no result expression.
    pub fn expand(
        &self,
        input: ExpanderInput<'_>,
        site: Span,
        cfg: Option<CfgEvaluator<'_>>,
    ) -> Result<Option<ExpanderOutput>> {
        let tokens = input.matcher_tokens(site)?;
        anyhow::ensure!(input.kind() == self.kind, "wrong invocation style");
        for arm in &self.arms {
            let (output, read_tokens, forwards_owner) = match arm {
                Arm::Rust {
                    rule,
                    unknown,
                    forwards_owner,
                } => {
                    let Some(expanded) = rule.expand(&tokens, site)? else {
                        continue;
                    };
                    let mut parts = expanded.iter();
                    let output = tokens::take_group(&mut parts)?;
                    let reads = tokens::take_group(&mut parts)?;
                    ((!unknown).then_some(output), reads, *forwards_owner)
                }
                Arm::Structured(arm) => {
                    let Some((output, reads)) = arm.expand(&input, site, cfg)? else {
                        continue;
                    };
                    (Some(output), reads, arm.forwards_owner)
                }
            };
            anyhow::ensure!(
                output.as_ref().is_none_or(within_limits) && within_limits(&read_tokens),
                "expander output too large"
            );
            let ParsedReads { roles, notes } =
                ParsedReads::parse(&read_tokens, &self.description_names)?;
            return Ok(Some(ExpanderOutput {
                output,
                reads: roles,
                notes,
                forwards_owner,
            }));
        }
        Ok(None)
    }

    /// Prepare a function-like call for body lowering. For an unfinished expression
    /// such as `query!("...", user.)`, completion can still use the receiver if the
    /// rule identifies that argument as an expression.
    pub fn body_syntax(
        &self,
        input: &TopSubtree,
        site: Span,
        cfg: Option<CfgEvaluator<'_>>,
        position: ExpansionParseKind,
    ) -> Result<Option<ExpanderBodySyntax>> {
        if let Some(expanded) = self.expand(ExpanderInput::Function(input), site, cfg)?
            && let Some(syntax) = ExpanderBodySyntax::from_expansion(expanded, site, position)
        {
            return Ok(Some(syntax));
        }

        ExpanderBodySyntax::recover_member(self, input, site, cfg, position)
    }
}
