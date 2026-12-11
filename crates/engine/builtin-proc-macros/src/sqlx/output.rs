use std::{collections::HashSet, fmt::Write as _};

use quote::ToTokens as _;
use rg_macro_expand::{
    ExpansionOrigin, ExpansionParseKind, ExpansionSyntax, expander_limits::within_limits,
};
use rg_syntax::{AstNode as _, Edition, ast};
use rg_tt::{Span, TokenOrigins, syntax_bridge::syntax_range_to_token_tree};

use super::{
    column::ColumnAlias,
    input::QueryResult,
    metadata::{Database, OfflineDescription},
};

impl OfflineDescription {
    pub(super) fn expand(
        &self,
        result: QueryResult,
        mut site: Span,
        position: ExpansionParseKind,
    ) -> Option<ExpansionSyntax> {
        let generated = self.generate(result)?;
        let expression = ast::Expr::parse(&generated, Edition::CURRENT).ok().ok()?;
        // The bundled rule supplies source locations for the arguments and named row type.
        // The wrapper and inferred fields have no matching text inside the written call.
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

    /// Keep SQLx's query wrapper so that `.fetch_one(...).await?` produces the
    /// inferred row or scalar type and `fetch_optional` can wrap it in `Option`.
    fn generate(&self, result: QueryResult) -> Option<String> {
        let (database, row) = match self.database {
            Database::Sqlite => ("Sqlite", "sqlite::SqliteRow"),
            Database::Postgres => ("Postgres", "postgres::PgRow"),
            Database::MySql => ("MySql", "mysql::MySqlRow"),
        };
        let columns = &self.describe.columns;
        let nullable = &self.describe.nullable;
        if columns.is_empty() || columns.len() != nullable.len() {
            return None;
        }
        let (declarations, record) = match result {
            QueryResult::Anonymous => (self.anonymous_record()?, "Record".to_owned()),
            QueryResult::Named(record) => (String::new(), record.to_token_stream().to_string()),
            QueryResult::Scalar => {
                let [column] = columns.as_slice() else {
                    return None;
                };
                // Expressions like `COUNT(*)` can have a name that is not a Rust identifier.
                let overrides = ColumnAlias::parse(&column.name)
                    .map(|alias| alias.overrides)
                    .unwrap_or_default();
                let ty = overrides.rust_type(self.database, column, nullable[0])?;
                return Some(format!(
                    "{{ ::sqlx::query_scalar::<::sqlx::{database}, {ty}>(\"\") }}"
                ));
            }
        };
        // A mapper returning the record gives `Map` its row type without needing to
        // decode values. This is also how SQLx uses a named row without `FromRow`.
        Some(format!(
            "{{ {declarations}
                ::sqlx::query::<::sqlx::{database}>(\"\").try_map(
                    |_: ::sqlx::{row}| -> ::sqlx::Result<{record}> {{
                        ::core::unimplemented!()
                    }},
                )
            }}"
        ))
    }

    fn anonymous_record(&self) -> Option<String> {
        let mut fields = String::new();
        let mut names = HashSet::new();
        for (column, &nullable) in self.describe.columns.iter().zip(&self.describe.nullable) {
            let alias = ColumnAlias::parse(&column.name)?;
            if !names.insert(alias.name.clone()) {
                return None;
            }
            let ty = alias.overrides.rust_type(self.database, column, nullable)?;
            writeln!(fields, "{}: {ty},", alias.name).ok()?;
        }
        Some(format!("struct Record {{ {fields} }}"))
    }
}
