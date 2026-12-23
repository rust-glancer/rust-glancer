use std::{fmt::Write as _, sync::Arc};

use anyhow::Result;
use expect_test::Expect;
use rg_ir_model::ProcMacroKind;
use rg_syntax::{SourceFile, TextRange, TextSize};
use rg_text::RustEdition;
use rg_tt::{Edition, Span, TopSubtree, span::ExpanderInputSource, syntax_bridge, tt::TokenTree};

use crate::{
    ExpanderDefinition, ExpanderInput, ExpanderOutput, ExpanderResult, ProcExpander,
    descriptions::DescriptionNames,
};

const ARGUMENTS: u32 = 1;
const OWNER: u32 = 2;

pub(super) enum Invocation<'a> {
    Function(&'a str),
    Attribute { arguments: &'a str, owner: &'a str },
    Derive(&'a str),
}

#[derive(Debug)]
pub(super) struct ExpanderFixture {
    expander: ProcExpander,
    descriptions: Arc<DescriptionNames>,
}

impl ExpanderFixture {
    pub(super) fn compile(kind: ProcMacroKind, rules: &str, descriptions: &[&str]) -> Result<Self> {
        let definition = ExpanderDefinition {
            export: "example".into(),
            kind,
            edition: RustEdition::Edition2024,
            rules: Arc::new(rules.to_owned()),
            description_names: Arc::new(DescriptionNames::from_vec(
                descriptions.iter().map(|name| (*name).to_owned()).collect(),
            )),
        };
        Ok(Self {
            expander: ProcExpander::compile(&definition)?,
            descriptions: definition.description_names,
        })
    }

    pub(super) fn expand(&self, invocation: Invocation<'_>) -> Result<Option<ExpanderOutput>> {
        match invocation {
            Invocation::Function(arguments) => {
                let tokens = Self::input_tokens(arguments, ARGUMENTS);
                let site = tokens.top_subtree().delimiter.open;
                self.expander
                    .expand(ExpanderInput::Function(&tokens), site, Default::default())
            }
            Invocation::Attribute { arguments, owner } => {
                let arguments = Self::input_tokens(arguments, ARGUMENTS);
                let owner = Self::input_tokens(owner, OWNER);
                let site = arguments.top_subtree().delimiter.open;
                self.expander.expand(
                    ExpanderInput::Attribute {
                        arguments: &arguments,
                        owner: &owner,
                    },
                    site,
                    Default::default(),
                )
            }
            Invocation::Derive(owner) => {
                let owner = Self::input_tokens(owner, OWNER);
                let site = owner.top_subtree().delimiter.open;
                self.expander
                    .expand(ExpanderInput::Derive(&owner), site, Default::default())
            }
        }
    }

    #[track_caller]
    pub(super) fn check(&self, invocation: Invocation<'_>, expected: Expect) {
        let result = self.expand(invocation).expect("expander should run");
        let actual = match result {
            Some(result) => self.render(&result),
            None => "no match\n".into(),
        };
        expected.assert_eq(&actual);
    }

    /// Preserve offsets into each snippet by removing the macro wrapper from its spans.
    fn input_tokens(input: &str, file: u32) -> TopSubtree {
        const PREFIX: &str = "example! {";
        let wrapped = format!("{PREFIX}{input}}}");
        let syntax = SourceFile::parse(&wrapped, Edition::Edition2024).syntax_node();
        let start = TextSize::of(PREFIX);
        let range = TextRange::at(start, TextSize::of(input));
        let source = ExpanderInputSource::new(0, file, 0, Edition::Edition2024);
        syntax_bridge::syntax_range_to_token_tree(
            &syntax,
            range,
            source.span(TextRange::default()),
            |range| source.span(range - start),
        )
        .expect("fixture input is a balanced token tree")
    }

    /// Show the expansion result and the origin of any read that is one written token.
    /// Positions distinguish repeated spellings in the invocation.
    fn render(&self, result: &ExpanderOutput) -> String {
        let mut rendered = match &result.output {
            ExpanderResult::Unknown => "unknown output\n".into(),
            ExpanderResult::Opaque(ty) => format!("opaque output: {ty}\n"),
            ExpanderResult::Rust(tokens) if tokens.iter().is_empty() => "empty output\n".into(),
            ExpanderResult::Rust(tokens) => format!("output: {tokens}\n"),
        };
        if result.forwards_owner() {
            rendered.push_str("keeps written item\n");
        }
        for read in &result.reads {
            write!(rendered, "read {:?}: {}", read.kind, read.tokens)
                .expect("writing to a string succeeds");
            let mut spans = read
                .tokens
                .view()
                .token_trees()
                .iter_flat_tokens()
                .filter_map(|token| match token {
                    TokenTree::Leaf(leaf) => Some(*leaf.span()),
                    TokenTree::Subtree(_) => None,
                });
            if let (Some(span), None) = (spans.next(), spans.next()) {
                Self::render_location(span, &mut rendered);
            }
            rendered.push('\n');
        }
        for note in &result.notes {
            write!(rendered, "note {}", self.descriptions[note.description_id])
                .expect("writing to a string succeeds");
            Self::render_location(note.token, &mut rendered);
            if let Some(target) = &note.target {
                write!(rendered, " -> {target}").expect("writing to a string succeeds");
            }
            rendered.push('\n');
        }
        rendered
    }

    fn render_location(span: Span, output: &mut String) {
        let Some(range) = span.expander_input_range() else {
            return;
        };
        let input = match span.anchor.file_id.raw_file_id() {
            ARGUMENTS => "arguments",
            OWNER => "item",
            _ => panic!("unexpected fixture input file"),
        };
        write!(output, " at {input} {range:?}").expect("writing to a string succeeds");
    }
}
