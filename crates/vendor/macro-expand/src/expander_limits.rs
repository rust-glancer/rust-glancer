//! Work shared by expander rules and ordinary macros reached from expander output.
//! Inspect flat tokens before parsing them, including repeated copies of a long literal.

use rg_tt::{
    TopSubtree,
    tt::{Leaf, LitKind, TokenTree},
};

use crate::mbe::{ExpandError, ExpandErrorKind};

/// The evaluator needs to distinguish an exhausted budget from a rule that
/// didn't match, even after a nested matcher has added context to its error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpansionLimit {
    Input,
    Output,
    Work,
}

impl std::fmt::Display for ExpansionLimit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Input => "expander input too large",
            Self::Output => "expander output too large",
            Self::Work => "expander work limit exceeded",
        })
    }
}

impl std::error::Error for ExpansionLimit {}

pub(crate) const MAX_WORK: usize = 65_536;

/// All strict matches, including probes inside a selector, share one invocation's budget.
pub struct ExpanderWork(std::cell::Cell<usize>);

impl Default for ExpanderWork {
    fn default() -> Self {
        Self(std::cell::Cell::new(MAX_WORK))
    }
}

impl ExpanderWork {
    /// Failed attempts count too. A later pattern only gets the remaining budget.
    pub(crate) fn run<T>(
        &self,
        f: impl FnOnce(&mut usize) -> Result<T, ExpandError>,
    ) -> anyhow::Result<T> {
        let mut remaining = self.0.get();
        let result = f(&mut remaining);
        self.0.set(remaining);
        result.map_err(|error| match &error.inner.1 {
            ExpandErrorKind::LimitExceeded => ExpansionLimit::Work.into(),
            _ => anyhow::anyhow!("{error}"),
        })
    }

    pub fn spend(&self, count: usize) -> Result<(), ExpansionLimit> {
        self.0.set(
            self.0
                .get()
                .checked_sub(count)
                .ok_or(ExpansionLimit::Work)?,
        );
        Ok(())
    }
}

pub const MAX_DESCENDANT_CALLS: usize = 256;
pub const MAX_TOKENS: usize = 16_384;
pub const MAX_DEPTH: usize = 48;
pub const MAX_BYTES: usize = 128 * 1024;

/// A long literal copied many times can exceed the byte limit even in a short token tree.
pub fn within_limits(tree: &TopSubtree) -> bool {
    let tokens = tree.view().token_trees();
    if tokens.len() > MAX_TOKENS {
        return false;
    }
    let mut bytes = 0;
    let mut ends = Vec::new();
    for (index, token) in tokens.iter_flat_tokens().enumerate() {
        while ends.last().is_some_and(|end| *end <= index) {
            ends.pop();
        }
        if let TokenTree::Subtree(subtree) = &token {
            if ends.len() >= MAX_DEPTH {
                return false;
            }
            ends.push(index + 1 + subtree.usize_len());
        }
        bytes += match token {
            TokenTree::Leaf(Leaf::Ident(name)) => name.sym.as_str().len() + 3,
            TokenTree::Leaf(Leaf::Literal(lit)) => {
                lit.text().len()
                    + lit.suffix().len()
                    + match lit.kind {
                        LitKind::StrRaw(n) | LitKind::ByteStrRaw(n) | LitKind::CStrRaw(n) => {
                            2 * usize::from(n)
                        }
                        _ => 0,
                    }
                    + 6
            }
            _ => 2,
        };
        if bytes > MAX_BYTES {
            return false;
        }
    }
    true
}
