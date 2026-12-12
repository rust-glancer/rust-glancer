//! Preserve the order of methods, types, constants and unexpanded macros.
use anyhow::{Context as _, Result};
use rg_syntax::{AstNode as _, SyntaxKind as K, SyntaxNode, ast};
use rg_tt::tt::{Delimiter, Ident, Leaf, TopSubtreeBuilder};

use super::{Document, Selection, Value};

impl Document<'_> {
    pub(super) fn members(&self, node: &SyntaxNode) -> Result<Value> {
        let list = node
            .children()
            .find_map(ast::AssocItemList::cast)
            .context("missing associated items")?;
        let mut items = Vec::new();
        for child in list.syntax().children() {
            if let Some(item) = ast::AssocItem::cast(child.clone()) {
                if !self.enabled(&item)? {
                    continue;
                }
            } else if ast::Attr::can_cast(child.kind()) {
                continue;
            }
            items.push(Value::Node(child));
        }
        Ok(Value::from(Selection::complete(items)))
    }

    pub(super) fn kind(&self, node: &SyntaxNode) -> Result<Value> {
        let tag = match node.kind() {
            K::FN => "method",
            K::TYPE_ALIAS | K::TYPE_PARAM => "type",
            K::CONST | K::CONST_PARAM => "const",
            K::LIFETIME_PARAM => "lifetime",
            K::MACRO_CALL => "macro",
            K::SELF_PARAM => "receiver",
            K::PARAM => {
                let param = ast::Param::cast(node.clone()).expect("parameter");
                if param.dotdotdot_token().is_some() {
                    "variadic"
                } else if param.pat().is_some() {
                    "typed"
                } else {
                    "unnamed"
                }
            }
            _ => "other",
        };
        let mut result = TopSubtreeBuilder::new(Delimiter::invisible_spanned(self.call.site));
        result.push(Leaf::Ident(Ident::new(tag, self.call.site)));
        Ok(Value::from(result.build()))
    }
}
