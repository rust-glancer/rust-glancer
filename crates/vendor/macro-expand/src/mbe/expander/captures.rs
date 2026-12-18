//! Expander rules read individual captures and render their own templates.
//! Only expose successful matches. Partial bindings are for macro_rules! recovery.

use anyhow::{Context as _, Result};
use rg_tt::{
    Span, TopSubtree,
    tt::{Delimiter, TopSubtreeBuilder, symbol::Symbol},
};

use super::{Binding, Bindings, MatcherInput, MetaVarKind};
use crate::{expander_limits::ExpanderWork, mbe::MetaTemplate};

/// A strict Rust pattern used by a proc-macro expander.
#[derive(Debug)]
pub struct ExpanderMatcher {
    pattern: MetaTemplate,
    span: Span,
}

impl ExpanderMatcher {
    /// Recognize a Rust capture such as `$name:ident` before a rule substitutes
    /// a literal identifier for `$name`.
    pub fn is_fragment(name: &str, site: Span) -> bool {
        MetaVarKind::parse(name, || site.ctx.edition()).is_some()
    }

    pub fn compile(pattern: &TopSubtree) -> Result<Self> {
        Ok(Self {
            pattern: MetaTemplate::parse_expander_pattern(pattern.iter())
                .map_err(|error| anyhow::anyhow!("{error}"))?,
            span: pattern.top_subtree().delimiter.open,
        })
    }

    /// Match the entire input, including any trailing punctuation.
    pub fn captures<'a>(
        &'a self,
        input: &'a TopSubtree,
        site: Span,
        work: &'a ExpanderWork,
    ) -> Result<Option<ExpanderCaptures<'a>>> {
        self.match_input(&mut MatcherInput::new(input), None, site, work)
    }

    /// On success, advance past the separator or to the end of the input.
    /// On a miss, the next pattern can try the same input.
    pub fn match_prefix<'a>(
        &'a self,
        input: &mut MatcherInput<'a>,
        separator: char,
        site: Span,
        work: &'a ExpanderWork,
    ) -> Result<Option<ExpanderCaptures<'a>>> {
        self.match_input(input, Some(separator), site, work)
    }

    fn match_input<'a>(
        &'a self,
        input: &mut MatcherInput<'a>,
        separator: Option<char>,
        site: Span,
        work: &'a ExpanderWork,
    ) -> Result<Option<ExpanderCaptures<'a>>> {
        let Some(bindings) =
            work.run(|budget| Bindings::match_strict(&self.pattern, input, separator, budget))?
        else {
            return Ok(None);
        };
        Ok(Some(ExpanderCaptures {
            bindings,
            span: self.span,
            site,
            work,
        }))
    }
}

/// Captured fragments borrow the input until a caller needs their tokens.
pub struct ExpanderCaptures<'a> {
    bindings: Bindings<'a>,
    span: Span,
    site: Span,
    work: &'a ExpanderWork,
}

impl ExpanderCaptures<'_> {
    pub fn get(&self, name: &str) -> Result<ExpanderCapture<'_>> {
        let binding = self
            .bindings
            .inner
            .get(&Symbol::new(name))
            .with_context(|| format!("missing matcher capture {name}"))?;
        Ok(ExpanderCapture {
            binding,
            captures: self,
        })
    }
}

/// A capture at a particular depth in a matcher repetition.
#[derive(Clone, Copy)]
pub struct ExpanderCapture<'a> {
    binding: &'a Binding<'a>,
    captures: &'a ExpanderCaptures<'a>,
}

impl<'a> ExpanderCapture<'a> {
    fn items(self) -> Option<&'a [Binding<'a>]> {
        match self.binding {
            Binding::Nested(items) => Some(items),
            Binding::Empty => Some(&[]),
            Binding::Fragment(_) | Binding::Missing(_) => None,
        }
    }

    /// An absent optional group has no iterations. A matched empty fragment
    /// (for example, a private item's visibility) is still a single fragment.
    pub fn repetitions(self) -> Result<impl ExactSizeIterator<Item = Self>> {
        let items = self.items().context("expected a repeated capture")?;
        Ok(items.iter().map(move |binding| Self { binding, ..self }))
    }

    /// Render a single fragment, or a flat sequence such as `$($arg:tt)*`.
    /// Use the same expression grouping, path separators and spacing as a Rust template.
    pub fn tokens(self) -> Result<TopSubtree> {
        let mut builder = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.captures.span));
        let items = self
            .items()
            .unwrap_or_else(|| std::slice::from_ref(self.binding));
        for binding in items {
            let Binding::Fragment(fragment) = binding else {
                anyhow::bail!("expected a single capture");
            };
            self.captures.work.spend(fragment.len())?;
            fragment.append(&mut builder, self.captures.span, self.captures.site, |_| {});
        }
        Ok(builder.build())
    }
}
