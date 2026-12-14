//! Applying compiled rules to the tokens of a macro invocation.

use std::{
    borrow::Cow,
    cell::{Cell, OnceCell},
    collections::HashSet,
    sync::Arc,
};

use anyhow::{Context as _, Result};
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax,
    expander_limits::{ExpanderWork, ExpansionLimit, within_limits},
};
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, DelimiterKind, Leaf, TokenTree, TopSubtreeBuilder},
};

use crate::{
    ExpanderBodySyntax, ExpanderDefinition, ExpanderInputRead, ExpanderNote,
    descriptions::DescriptionNames,
    language::{Arm, ArmOutputKind, RuleFile},
    reads::ParsedReads,
    structured::{Document, Rendered},
    tokens,
};

/// State shared by all attempted arms, including ordinary Rust matching.
/// The input belongs to this call and is never stored in a compiled rule.
pub(crate) struct Invocation<'a> {
    pub(crate) site: Span,
    pub(crate) defining_crate: Option<(u32, u32)>,
    pub(crate) work: ExpanderWork,
    pub(crate) incomplete: Cell<bool>,
    input: &'a TopSubtree,
    leaves: OnceCell<HashSet<Leaf>>,
}

impl Invocation<'_> {
    pub(crate) fn spend(&self, count: usize) -> Result<()> {
        Ok(self.work.spend(count)?)
    }

    /// A generated name like `OrderBuilder` can point back to `Order` for
    /// navigation. A note needs the original spelling as well as that span.
    pub(crate) fn copied(&self, leaf: &Leaf) -> Result<bool> {
        let tokens = self.input.view().token_trees();
        if self.leaves.get().is_none() {
            self.spend(tokens.len())?;
        }
        let leaves = self.leaves.get_or_init(|| {
            tokens
                .iter_flat_tokens()
                .filter_map(|tt| match tt {
                    TokenTree::Leaf(leaf) => Some(leaf),
                    TokenTree::Subtree(_) => None,
                })
                .collect()
        });
        Ok(leaves.contains(leaf))
    }

    pub(crate) fn append(&self, output: &mut TopSubtreeBuilder, tokens: &TopSubtree) -> Result<()> {
        let view = tokens.view().token_trees();
        self.spend(view.len())?;
        output.extend_with_tt(view);
        Ok(())
    }

    pub(crate) fn empty(&self) -> TopSubtree {
        TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.site)).build()
    }
}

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

/// What happens to the item after an attribute matches. Only a replacement
/// needs the generated items to stand in for the original declaration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttributeEffect {
    /// The output contains only siblings of the original item.
    Keep,
    Replace,
    Remove,
}

/// What a matched rule tells the editor about this invocation. The result, the
/// input to analyze, and help attached to individual tokens are separate. A rule
/// can attach a note to a SQL string when it only supplies a return type.
pub struct ExpanderOutput<T = ExpanderResult<TopSubtree>> {
    pub output: T,
    pub reads: Vec<ExpanderInputRead>,
    pub notes: Vec<ExpanderNote>,
    pub attribute: Option<AttributeEffect>,
    // An unfinished entry can hide an expression even in a successful match.
    incomplete: bool,
}

impl<T> ExpanderOutput<T> {
    pub fn forwards_owner(&self) -> bool {
        matches!(self.attribute, Some(AttributeEffect::Keep))
    }

    /// Only the generated result changes when we parse or check it. Keep
    /// the input information even when that check fails.
    pub fn map_output<U>(self, map: impl FnOnce(T) -> U) -> ExpanderOutput<U> {
        ExpanderOutput {
            output: map(self.output),
            reads: self.reads,
            notes: self.notes,
            attribute: self.attribute,
            incomplete: self.incomplete,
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
    defining_crate: Option<(u32, u32)>,
    description_names: Arc<DescriptionNames>,
}

impl ProcExpander {
    pub fn compile(definition: &ExpanderDefinition) -> Result<Self> {
        let file = RuleFile::parse(&definition.rules, definition.edition)?;
        Self::from_file(definition, &file)
    }

    pub(crate) fn from_file(definition: &ExpanderDefinition, file: &RuleFile) -> Result<Self> {
        Ok(Self {
            kind: definition.kind,
            arms: file.compile(definition)?,
            defining_crate: None,
            description_names: Arc::clone(&definition.description_names),
        })
    }

    /// Give `$crate` written in a rule the identity of the crate that defines the
    /// macro. A caller may have reached the same macro through a re-export.
    pub fn bind_dollar_crate(&mut self, package: u32, target: u32) {
        self.defining_crate = Some((package, target));
        for arm in &mut self.arms {
            if let Arm::Rust { rule, .. } = arm {
                rule.bind_dollar_crate(package, target);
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
        let call = Invocation {
            site,
            defining_crate: self.defining_crate,
            input: &tokens,
            work: ExpanderWork::default(),
            incomplete: Cell::new(false),
            leaves: OnceCell::new(),
        };
        let doc = Document::new(&call, cfg);
        for arm in &self.arms {
            let Rendered {
                kind,
                output,
                reads: read_tokens,
                incomplete,
            } = match arm {
                Arm::Rust { rule, kind } => {
                    let Some(expanded) = rule.expand(&tokens, site, &call.work)? else {
                        continue;
                    };
                    let mut parts = expanded.iter();
                    Rendered {
                        kind: *kind,
                        output: tokens::take_group(&mut parts)?,
                        reads: tokens::take_group(&mut parts)?,
                        incomplete: false,
                    }
                }
                Arm::Structured(arm) => {
                    let Some(parts) = arm.expand(&input, &tokens, &doc)? else {
                        continue;
                    };
                    parts
                }
            };
            // A replacement guarded by a template condition can recognize
            // the item but decline to rewrite it. Only deliberate removal
            // should hide the written declaration.
            let (attribute, output) = match kind {
                ArmOutputKind::Attribute(effect) => {
                    let effect = if effect == AttributeEffect::Replace && output.iter().is_empty() {
                        AttributeEffect::Keep
                    } else {
                        effect
                    };
                    (Some(effect), ExpanderResult::Rust(output))
                }
                ArmOutputKind::Rust => (None, ExpanderResult::Rust(output)),
                ArmOutputKind::Opaque => (None, ExpanderResult::Opaque(output)),
                ArmOutputKind::Unknown => (None, ExpanderResult::Unknown),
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
                ParsedReads::parse(&read_tokens, &self.description_names, &call)
                    .context(ExpanderFailure::Reads)?;
            // A malformed read must not let an attribute hide the function.
            // Function-like macros parse reads in the body, where completion
            // can repair an unfinished member access such as `request.`.
            if !matches!(input, ExpanderInput::Function(_)) {
                for role in &roles {
                    role.check_syntax().context(ExpanderFailure::Reads)?;
                }
            }
            return Ok(Some(ExpanderOutput {
                output,
                reads: roles,
                notes,
                attribute,
                incomplete,
            }));
        }
        Ok(None)
    }

    /// Prepare a function-like call for body lowering. A rule can identify
    /// a Rust argument even while the user is typing `user.` or `settings::`.
    pub fn body_syntax(
        &self,
        input: &TopSubtree,
        site: Span,
        cfg: Option<CfgEvaluator<'_>>,
        position: ExpansionParseKind,
    ) -> Result<Option<ExpanderBodySyntax>> {
        let expansion = self.expand(ExpanderInput::Function(input), site, cfg)?;
        let incomplete = expansion.as_ref().is_some_and(|result| result.incomplete);
        let syntax =
            expansion.map(|output| ExpanderBodySyntax::from_expansion(output, site, position));
        if !incomplete && syntax.as_ref().is_some_and(|s| s.output.is_ok()) {
            return Ok(syntax);
        }
        // Keep the other arguments and the status of the original call.
        let recovered = ExpanderBodySyntax::recover_reads(self, input, site, cfg, position);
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
