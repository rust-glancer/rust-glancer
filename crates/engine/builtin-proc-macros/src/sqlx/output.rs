use std::collections::HashSet;

use proc_macro2::TokenStream;
use quote::{ToTokens as _, quote};

use super::{
    column::ColumnAlias,
    input::QueryResult,
    metadata::{Database, OfflineDescription},
};

impl OfflineDescription {
    /// Keep SQLx's query wrapper so that `.fetch_one(...).await?` produces the
    /// inferred row or scalar type and `fetch_optional` can wrap it in `Option`.
    pub(super) fn expand(&self, result: QueryResult) -> Option<TokenStream> {
        let (database, row) = match self.database {
            Database::Sqlite => (quote!(Sqlite), quote!(sqlite::SqliteRow)),
            Database::Postgres => (quote!(Postgres), quote!(postgres::PgRow)),
            Database::MySql => (quote!(MySql), quote!(mysql::MySqlRow)),
        };
        let columns = &self.describe.columns;
        let nullable = &self.describe.nullable;
        if columns.is_empty() || columns.len() != nullable.len() {
            return None;
        }
        let (declarations, record) = match result {
            QueryResult::Anonymous => (self.anonymous_record()?, quote!(Record)),
            QueryResult::Named(record) => (TokenStream::new(), record.into_token_stream()),
            QueryResult::Scalar => {
                let [column] = columns.as_slice() else {
                    return None;
                };
                // Expressions like `COUNT(*)` can have a name that is not a Rust identifier.
                let overrides = ColumnAlias::parse(&column.name)
                    .map(|alias| alias.overrides)
                    .unwrap_or_default();
                let ty = overrides.rust_type(self.database, column, nullable[0])?;
                return Some(quote!({ ::sqlx::query_scalar::<::sqlx::#database, #ty>("") }));
            }
        };
        // A mapper returning the record gives `Map` its row type without needing to
        // decode values. This is also how SQLx uses a named row without `FromRow`.
        Some(quote!({
            #declarations
            ::sqlx::query::<::sqlx::#database>("").try_map(
                |_: ::sqlx::#row| -> ::sqlx::Result<#record> {
                    ::core::unimplemented!()
                },
            )
        }))
    }

    fn anonymous_record(&self) -> Option<TokenStream> {
        let mut fields = TokenStream::new();
        let mut names = HashSet::new();
        for (column, &nullable) in self.describe.columns.iter().zip(&self.describe.nullable) {
            let ColumnAlias { name, overrides } = ColumnAlias::parse(&column.name)?;
            if !names.insert(name.clone()) {
                return None;
            }
            let ty = overrides.rust_type(self.database, column, nullable)?;
            fields.extend(quote!(#name: #ty,));
        }
        Some(quote!(struct Record { #fields }))
    }
}
