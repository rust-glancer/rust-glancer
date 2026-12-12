//! Applying compiled rules to the tokens of a macro invocation.

use std::{borrow::Cow, sync::Arc};

use anyhow::{Context as _, Result};
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax,
    expander_limits::{ExpansionLimit, within_limits},
};
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, DelimiterKind, TopSubtreeBuilder},
};

use crate::{
    ExpanderBodySyntax, ExpanderDefinition, ExpanderInputRead, ExpanderNote,
    descriptions::DescriptionNames,
    language::{Arm, ArmOutputKind},
    reads::ParsedReads,
    tokens,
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
                    ExpansionLimit::Input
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
        anyhow::ensure!(within_limits(&tokens), ExpansionLimit::Input);
        Ok(tokens)
    }
}

/// Reasons safe to report for an invocation. Parser and matcher errors can
/// contain text from the caller, so keep their detailed messages in the
/// registry tools and only expose the category to the editor's logs.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum ExpanderFailure {
    #[error("{0}")]
    Limit(ExpansionLimit),
    #[error("could not capture item tokens")]
    Capture,
    #[error("rule evaluation failed")]
    Evaluation,
    #[error("invalid reads clause")]
    Reads,
    #[error("generated Rust failed to parse")]
    Syntax,
    #[error("generated Rust contains unsupported items")]
    Unsupported,
    #[error("opaque result outside an expression or statement")]
    OpaquePosition,
}

impl ExpanderFailure {
    pub fn evaluation(error: &anyhow::Error) -> Self {
        if let Some(limit) = error.downcast_ref::<ExpansionLimit>() {
            Self::Limit(*limit)
        } else if let Some(reason) = error.downcast_ref::<Self>() {
            *reason
        } else {
            Self::Evaluation
        }
    }
}

/// What a matched rule tells the editor about this invocation. The result, the
/// input to analyze, and help attached to individual tokens are separate. A rule
/// can attach a note to a SQL string when it only supplies a return type.
pub struct ExpanderOutput<T = ExpanderResult<TopSubtree>> {
    pub output: T,
    pub reads: Vec<ExpanderInputRead>,
    pub notes: Vec<ExpanderNote>,
    /// An attribute arm that returns its captured item unchanged can leave the original
    /// declaration in place. This keeps its parameters and body in their written scopes.
    pub forwards_owner: bool,
}

impl<T> ExpanderOutput<T> {
    /// Only the generated result changes when we parse or check it. Keep
    /// the input information even when that check fails.
    pub fn map_output<U>(self, map: impl FnOnce(T) -> U) -> ExpanderOutput<U> {
        ExpanderOutput {
            output: map(self.output),
            reads: self.reads,
            notes: self.notes,
            forwards_owner: self.forwards_owner,
        }
    }
}

impl ExpanderOutput {
    /// Only the result depends on the call position. Keep the input reads and notes
    /// even when the template cannot be parsed there. A matched `unknown` arm is
    /// distinguishable from a malformed template and from an unmatched invocation.
    pub fn parse(
        self,
        position: ExpansionParseKind,
    ) -> ExpanderOutput<Result<ExpanderResult<ExpansionSyntax>, ExpanderFailure>> {
        let parse = |tokens, kind| {
            // Both the rule and built-in generators bound their output before parsing.
            let syntax = ExpansionOrigin::ProcExpander
                .parse(tokens, kind)
                .ok_or(ExpanderFailure::Unsupported)?;
            if !syntax.parse.parse_errors().is_empty() {
                return Err(ExpanderFailure::Syntax);
            }
            Ok(syntax)
        };
        self.map_output(|output| match output {
            ExpanderResult::Rust(tokens) => parse(tokens, position).map(ExpanderResult::Rust),
            // A call to a rule with `opaque(Row)` produces a value with type `Row`.
            // The value can also be used as a statement, as in `make_row!();`.
            ExpanderResult::Opaque(tokens)
                if matches!(
                    position,
                    ExpansionParseKind::Expr | ExpansionParseKind::Statements
                ) =>
            {
                parse(tokens, ExpansionParseKind::Type).map(ExpanderResult::Opaque)
            }
            ExpanderResult::Opaque(_) => Err(ExpanderFailure::OpaquePosition),
            ExpanderResult::Unknown => Ok(ExpanderResult::Unknown),
        })
    }
}

/// What the rule supplies in place of the macro call.
pub enum ExpanderResult<T> {
    /// Generated Rust, which can be empty when a derive contributes no items.
    Rust(T),
    /// The type tokens from `opaque(Type)`. In `opaque(Vec<$ty>)`, the captured
    /// type tokens keep their source positions for navigation in the caller.
    Opaque(T),
    /// A matched rule that only describes reads or notes.
    Unknown,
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
                    output_kind,
                    forwards_owner,
                } => {
                    let Some(expanded) = rule.expand(&tokens, site)? else {
                        continue;
                    };
                    let mut parts = expanded.iter();
                    let output = tokens::take_group(&mut parts)?;
                    let reads = tokens::take_group(&mut parts)?;
                    let output = match output_kind {
                        ArmOutputKind::Rust => ExpanderResult::Rust(output),
                        ArmOutputKind::Opaque => ExpanderResult::Opaque(output),
                        ArmOutputKind::Unknown => ExpanderResult::Unknown,
                    };
                    (output, reads, *forwards_owner)
                }
                Arm::Structured(arm) => {
                    let Some((output, reads)) = arm.expand(&input, site, cfg)? else {
                        continue;
                    };
                    (ExpanderResult::Rust(output), reads, arm.forwards_owner)
                }
            };
            let output_within_limits = match &output {
                ExpanderResult::Rust(tokens) | ExpanderResult::Opaque(tokens) => {
                    within_limits(tokens)
                }
                ExpanderResult::Unknown => true,
            };
            anyhow::ensure!(
                output_within_limits && within_limits(&read_tokens),
                ExpansionLimit::Output
            );
            let ParsedReads { roles, notes } =
                ParsedReads::parse(&read_tokens, &self.description_names)
                    .context(ExpanderFailure::Reads)?;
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
        let syntax = self
            .expand(ExpanderInput::Function(input), site, cfg)?
            .map(|output| ExpanderBodySyntax::from_expansion(output, site, position));
        if syntax.as_ref().is_some_and(|s| s.output.is_ok()) {
            return Ok(syntax);
        }
        // A repaired match only contributes the expression with the missing
        // member. Keep the other arguments and the status of the original call.
        let recovered = ExpanderBodySyntax::recover_member(self, input, site, cfg, position);
        if let Some(mut syntax) = syntax {
            if let Ok(reads) = recovered {
                syntax.reads.extend(reads);
            }
            return Ok(Some(syntax));
        }
        let reads = recovered?;
        Ok((!reads.is_empty()).then_some(ExpanderBodySyntax {
            output: Ok(ExpanderResult::Unknown),
            reads,
            notes: Vec::new(),
        }))
    }
}
