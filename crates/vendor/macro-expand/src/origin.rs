use std::sync::Arc;

use rg_std::{MemorySize, Shrink};
use rg_syntax::{AstNode as _, ast};
use rg_tt::TopSubtree;
use wincode::{SchemaRead, SchemaWrite};

use crate::{ExpansionParseKind, ExpansionSyntax, expander_limits};

/// A declarative macro called from an expander inherits the expander's limits and produces
/// read-only syntax. Keep that origin with the output when another call is expanded or saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SchemaRead, SchemaWrite, MemorySize, Shrink)]
#[wincode(tag_encoding = "u8")]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum ExpansionOrigin {
    Rust,
    ProcExpander,
}

impl ExpansionOrigin {
    pub fn is_from_proc_expander(self) -> bool {
        self == Self::ProcExpander
    }

    /// Check expander output before making it available to any collector. A rule can generate
    /// declarations in the caller's file, but a new file edge or macro definition would keep
    /// producing work outside that expansion. Parse errors are handled by the caller, since
    /// completion can use a partially typed expression.
    pub fn parse(self, tokens: TopSubtree, kind: ExpansionParseKind) -> Option<ExpansionSyntax> {
        if self.is_from_proc_expander() && !expander_limits::within_limits(&tokens) {
            return None;
        }
        let (parse, span_map) = ExpansionSyntax::parse_token_tree(&tokens, kind);
        if self.is_from_proc_expander()
            && parse.syntax_node().descendants().any(|node| {
                ast::Module::cast(node.clone()).is_some_and(|m| m.item_list().is_none())
                    || ast::MacroRules::can_cast(node.kind())
                    || ast::MacroDef::can_cast(node.kind())
                    || ast::Attr::cast(node).is_some_and(|a| {
                        a.skip_cfg_attrs()
                            .iter()
                            .any(|meta| meta.simple_name().is_some_and(|s| s == "path"))
                    })
            })
        {
            return None;
        }
        Some(ExpansionSyntax {
            origin: self,
            parse,
            span_map,
            item_tokens: (kind == ExpansionParseKind::Items).then(|| Arc::new(tokens)),
            transformed_inputs: Vec::new(),
        })
    }
}
