//! A copied header includes the punctuation and attributes inside the
//! parameter list, even when a rule separately visits just the active rows.

use anyhow::{Context as _, Result};
use rg_syntax::{AstNode as _, SyntaxNode, T, TextRange, ast};

use super::{Document, Selection, Value};

impl Document<'_> {
    pub(super) fn qualifiers(&self, node: &SyntaxNode) -> Result<Value> {
        // Extract the range between visibility and the declaration keyword.
        // An ABI such as `extern "C"` is one syntax node in that range.
        let end = node
            .children_with_tokens()
            .find(|t| matches!(t.kind(), T![fn] | T![impl] | T![trait]))
            .context("missing declaration keyword")?
            .text_range()
            .start();
        let start = node
            .children_with_tokens()
            .find(|t| {
                !t.kind().is_trivia()
                    && !ast::Attr::can_cast(t.kind())
                    && !ast::Visibility::can_cast(t.kind())
            })
            .context("missing declaration")?
            .text_range()
            .start();
        Ok(Value::from(self.range(node, TextRange::new(start, end))?))
    }

    pub(super) fn signature(&self, node: &SyntaxNode) -> Result<Value> {
        let start = node
            .children_with_tokens()
            .find(|t| !t.kind().is_trivia() && !ast::Attr::can_cast(t.kind()))
            .context("missing function header")?
            .text_range()
            .start();
        let end = node
            .children_with_tokens()
            .find(|t| ast::BlockExpr::can_cast(t.kind()) || t.kind() == T![;])
            .context("missing function body or semicolon")?
            .text_range()
            .start();
        Ok(Value::from(self.range(node, TextRange::new(start, end))?))
    }

    pub(super) fn params(&self, node: &SyntaxNode) -> Result<Value> {
        let list = node
            .children()
            .find_map(ast::ParamList::cast)
            .context("missing parameter list")?;
        let mut params = self.collect_enabled(list.self_param().into_iter())?;
        params.extend(self.collect_enabled(list.params())?);
        Ok(Value::from(Selection::complete(params)))
    }
}
