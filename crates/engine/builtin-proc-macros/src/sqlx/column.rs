use quote::ToTokens as _;
use syn::{
    Ident, Token, Type,
    parse::{Parse, ParseStream},
};

use super::metadata::{Column, Database};

/// A SQL alias can carry Rust overrides, as in `name!: String`. Keep the
/// name separate so the generated struct only gets the field name.
pub(super) struct ColumnAlias {
    pub(super) name: Ident,
    pub(super) overrides: ColumnOverride,
}

impl ColumnAlias {
    pub(super) fn parse(alias: &str) -> Option<Self> {
        let (name, overrides) = alias.split_at(alias.find(['!', '?', ':']).unwrap_or(alias.len()));
        Some(Self {
            name: syn::parse_str(&format!("r#{name}")).ok()?,
            overrides: syn::parse_str(overrides).ok()?,
        })
    }
}

#[derive(Default)]
pub(super) struct ColumnOverride {
    nullable: Option<bool>,
    ty: Option<Type>,
}

impl ColumnOverride {
    pub(super) fn rust_type(
        &self,
        database: Database,
        column: &Column,
        nullable: Option<bool>,
    ) -> Option<String> {
        let ty = match &self.ty {
            Some(Type::Infer(_)) => return None,
            Some(ty) => ty.to_token_stream().to_string(),
            None => database.rust_type(&column.type_info)?.to_owned(),
        };
        if self.nullable.or(nullable).unwrap_or(true) {
            Some(format!("::core::option::Option<{ty}>"))
        } else {
            Some(ty)
        }
    }
}

impl Parse for ColumnOverride {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let nullable = if input.peek(Token![!]) {
            input.parse::<Token![!]>()?;
            Some(false)
        } else if input.peek(Token![?]) {
            input.parse::<Token![?]>()?;
            Some(true)
        } else {
            None
        };
        let ty = if input.peek(Token![:]) {
            input.parse::<Token![:]>()?;
            Some(input.parse()?)
        } else {
            None
        };
        Ok(Self { nullable, ty })
    }
}
