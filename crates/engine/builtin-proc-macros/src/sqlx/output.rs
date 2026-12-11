use std::{collections::HashSet, fmt::Write as _};

use rg_macro_expand::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax, expander_limits::within_limits,
};
use rg_syntax::{AstNode as _, Edition, ast};
use rg_tt::{Span, TokenOrigins, syntax_bridge::syntax_range_to_token_tree};

use super::metadata::{SqliteDescription, SqliteType};

impl SqliteType {
    fn rust_type(&self) -> Option<&'static str> {
        Some(match self {
            Self::Bool => "bool",
            Self::Int4 => "i32",
            Self::Integer => "i64",
            Self::Float => "f64",
            Self::Text => "::std::string::String",
            Self::Blob => "::std::vec::Vec<u8>",
            Self::Unsupported => return None,
        })
    }
}

impl SqliteDescription {
    /// Model the query wrapper and the row type it produces.
    /// If the cached description says `name` is nullable text, the row from
    /// `query!(...).fetch_one(...).await?` has a `name: Option<String>` field.
    pub(super) fn expand(
        &self,
        mut site: Span,
        position: ExpansionParseKind,
    ) -> Option<ExpansionSyntax> {
        if self.columns.is_empty() || self.columns.len() != self.nullable.len() {
            return None;
        }
        let mut fields = String::new();
        let mut names = HashSet::new();
        for (column, nullable) in self.columns.iter().zip(&self.nullable) {
            // SQLx can put an override such as `name!: String` in a column alias.
            // Accept plain field names here. Raw identifiers allow keyword names.
            let name = syn::parse_str::<syn::Ident>(&format!("r#{}", column.name)).ok()?;
            if !names.insert(name.clone()) {
                return None;
            }
            let ty = column.type_info.rust_type()?;
            if nullable.unwrap_or(true) {
                writeln!(fields, "{name}: ::core::option::Option<{ty}>,").ok()?;
            } else {
                writeln!(fields, "{name}: {ty},").ok()?;
            }
        }

        // Use the same query wrapper as SQLx. The callback's signature gives
        // the wrapper its row type, and the body can be a stub for inference.
        // The rule already supplies the bind expressions as editor reads.
        //
        // Every supported column type is Unpin. State that directly so SQLx's
        // Map methods do not need to prove it through String and Vec internals.
        let generated = format!(
            "{{ struct Record {{ {fields} }}
                impl ::core::marker::Unpin for Record {{}}
                ::sqlx::query::<::sqlx::Sqlite>(\"\").try_map(
                    |_: ::sqlx::sqlite::SqliteRow| -> ::sqlx::Result<Record> {{
                        ::core::unimplemented!()
                    }},
                )
            }}"
        );
        let expression = ast::Expr::parse(&generated, Edition::CURRENT).ok().ok()?;
        // These tokens have no matching text inside the written call.
        site.origins = TokenOrigins::synthetic(site.origins.first());
        let node = expression.syntax();
        let tokens = syntax_range_to_token_tree(node, node.text_range(), site, |_| site)?;
        if !within_limits(&tokens) {
            return None;
        }
        let expansion = ExpansionOrigin::ProcExpander.parse(tokens, position)?;
        expansion
            .parse
            .parse_errors()
            .is_empty()
            .then_some(expansion)
    }
}
