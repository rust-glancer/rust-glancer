use std::rc::Rc;

use anyhow::Result;
use rg_syntax::SyntaxNode;
use rg_tt::TopSubtree;

use super::{Captures, Document, Selection};

/// What a structured rule has bound so far. A field stays a syntax node so a
/// later step can ask for its type. An option match keeps its named captures in
/// a record. Rendering turns the selected node or capture back into tokens.
#[derive(Clone)]
pub(crate) enum Value {
    /// The requested first entry could be in the unread part of its option list.
    Unknown,
    Node(SyntaxNode),
    Repeated(Rc<[Self]>),
    List(Rc<Selection<Self>>),
    // Several selections can keep the same option. Copying it into
    // another row should not copy every capture in its pattern.
    Record(Rc<Captures>),
    Tokens(Rc<TopSubtree>),
}

impl From<Selection<Self>> for Value {
    fn from(selection: Selection<Self>) -> Self {
        Self::List(Rc::new(selection))
    }
}

impl From<TopSubtree> for Value {
    fn from(value: TopSubtree) -> Self {
        Self::Tokens(Rc::new(value))
    }
}

impl Value {
    pub(super) fn tokens(&self, doc: &Document<'_>) -> Result<TopSubtree> {
        match self {
            Self::Node(node) => doc.range(node, node.text_range()),

            Self::Tokens(tokens) => {
                doc.call.spend(tokens.view().token_trees().len())?;
                Ok((**tokens).clone())
            }
            _ => anyhow::bail!("expected Rust tokens"),
        }
    }

    pub(super) fn list(self) -> Result<Rc<Selection<Self>>> {
        match self {
            Self::List(items) => Ok(items),
            Self::Unknown => Ok(Rc::new(Selection {
                items: Vec::new(),
                complete: false,
            })),
            _ => anyhow::bail!("expected a list"),
        }
    }

    pub(super) fn count(&self, depth: usize, doc: &Document<'_>) -> Result<usize> {
        let Self::Repeated(items) = self else {
            anyhow::bail!("expected a repetition")
        };
        if depth == 0 {
            return Ok(items.len());
        }
        doc.call.spend(items.len())?;
        items.iter().map(|v| v.count(depth - 1, doc)).sum()
    }
}
