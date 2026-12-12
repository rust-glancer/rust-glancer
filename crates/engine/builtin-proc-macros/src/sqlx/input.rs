use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use proc_macro2::TokenStream;
use rg_tt::TopSubtree;
use syn::{
    Ident, LitBool, LitStr, Token,
    parse::{Parse, ParseStream},
    punctuated::Punctuated,
};

use crate::BuiltinError;

pub(super) enum QueryResult {
    Anonymous,
    Named(syn::Path),
    Scalar,
}

enum QuerySource {
    Inline(String),
    File(PathBuf),
}

/// The public SQLx macros forward to one export with a source and a result shape.
/// For example, `query_file_as!(Account, "queries/account.sql", id)` forwards
/// `record = Account, source_file = "queries/account.sql", args = [id]`.
pub(super) struct Query {
    source: QuerySource,
    pub(super) result: QueryResult,
}

impl Query {
    pub(super) fn parse(input: &TopSubtree) -> Option<Self> {
        syn::parse_str(&input.view().token_trees().to_string()).ok()
    }

    /// SQLx resolves file paths from the calling package's manifest directory.
    pub(super) fn sql(
        &self,
        package_root: &Path,
        read: &mut impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
    ) -> Result<Arc<str>, BuiltinError> {
        match &self.source {
            QuerySource::Inline(sql) => Ok(Arc::from(sql.as_str())),
            QuerySource::File(path) => read(&package_root.join(path))
                .map_err(BuiltinError::Read)?
                .ok_or(BuiltinError::MissingInput),
        }
    }
}

impl Parse for Query {
    fn parse(input: ParseStream<'_>) -> syn::Result<Self> {
        let mut source = None;
        let mut result = QueryResult::Anonymous;
        while !input.is_empty() {
            let key: Ident = input.parse()?;
            input.parse::<Token![=]>()?;
            match key.to_string().as_str() {
                "source" if source.is_none() => {
                    let parts = Punctuated::<LitStr, Token![+]>::parse_separated_nonempty(input)?;
                    source = Some(QuerySource::Inline(
                        parts.iter().map(LitStr::value).collect(),
                    ));
                }
                "source_file" if source.is_none() => {
                    let path = input.parse::<LitStr>()?;
                    let file = PathBuf::from(path.value());
                    if file.is_absolute()
                        || file.parent().is_none_or(|dir| dir.as_os_str().is_empty())
                    {
                        return Err(syn::Error::new(
                            path.span(),
                            "expected a package-relative SQL file path",
                        ));
                    }
                    source = Some(QuerySource::File(file));
                }
                "record" if matches!(result, QueryResult::Anonymous) => {
                    result = QueryResult::Named(input.parse()?);
                }
                "scalar" if matches!(result, QueryResult::Anonymous) => {
                    input.parse::<Token![_]>()?;
                    result = QueryResult::Scalar;
                }
                "args" => {
                    // The rule already handles bind expressions, including unfinished ones.
                    let args;
                    syn::bracketed!(args in input);
                    args.parse::<TokenStream>()?;
                }
                "checked" => {
                    let checked: LitBool = input.parse()?;
                    if !checked.value {
                        return Err(syn::Error::new(checked.span, "expected a checked query"));
                    }
                }
                _ => return Err(syn::Error::new(key.span(), "unexpected SQLx query option")),
            }
            if !input.is_empty() {
                input.parse::<Token![,]>()?;
            }
        }
        let source = source.ok_or_else(|| input.error("expected a query source"))?;
        Ok(Self { source, result })
    }
}
