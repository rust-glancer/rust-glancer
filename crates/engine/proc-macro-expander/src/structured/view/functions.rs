//! A copied header includes the punctuation and attributes inside the
//! parameter list, even when a rule separately visits just the active rows.

use anyhow::{Context as _, Result};
use rg_syntax::{AstNode as _, SyntaxNode, T, TextRange, ast};

use super::{Document, Value};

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
        self.project_range(node, TextRange::new(start, end))
    }

    pub(super) fn signature(&self, node: &SyntaxNode) -> Result<Value> {
        let start = node
            .children_with_tokens()
            .find(|t| !t.kind().is_trivia() && !ast::Attr::can_cast(t.kind()))
            .context("missing function header")?
            .text_range()
            .start();
        let Some(end) = node
            .children_with_tokens()
            .find(|t| ast::BlockExpr::can_cast(t.kind()) || t.kind() == T![;])
        else {
            return Ok(Value::Unknown);
        };
        self.project_range(node, TextRange::new(start, end.text_range().start()))
    }

    pub(super) fn params(&self, node: &SyntaxNode) -> Result<Value> {
        let Some(list) = node.children().find_map(ast::ParamList::cast) else {
            return Ok(Value::Unknown);
        };
        let params = list
            .self_param()
            .into_iter()
            .map(ast::AnyHasAttrs::from)
            .chain(list.params().map(ast::AnyHasAttrs::from));
        Ok(Value::from(self.collect_enabled(&list, params)?))
    }
}
