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
    /// An unfinished declaration or option prevented us from reading this value.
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
    /// Keep a declaration available for further projections even if we can't
    /// copy it as a whole. For example, `field:` still has a name.
    pub(super) fn tokens(&self, doc: &Document<'_>) -> Result<Option<TopSubtree>> {
        match self {
            Self::Unknown => Ok(None),
            Self::Node(node) => doc.node_tokens(node),
            Self::Tokens(tokens) => {
                doc.call.spend(tokens.view().token_trees().len())?;
                Ok(Some((**tokens).clone()))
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
