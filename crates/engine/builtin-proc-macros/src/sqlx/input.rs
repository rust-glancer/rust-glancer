use rg_tt::{
    TopSubtree,
    tt::{DelimiterKind, Leaf, LitKind},
};

/// The written SQL text after Rust string escapes have been decoded.
pub(super) struct Query(String);

impl Query {
    /// Extract the SQL from a forwarded call such as
    /// `expand_query!(source = "SELECT id FROM account WHERE id = ?", args = [id])`.
    /// We only need the literal for the cache lookup. The rule handles the bind
    /// expressions, and a missing `checked` flag means the query is checked.
    pub(super) fn parse(input: &TopSubtree) -> Option<Self> {
        let mut tokens = input.iter();
        if tokens.expect_ident().ok()?.sym.as_str() != "source" {
            return None;
        }
        tokens.expect_char('=').ok()?;
        let Leaf::Literal(sql) = tokens.expect_literal().ok()? else {
            return None;
        };
        if !matches!(sql.kind, LitKind::Str | LitKind::StrRaw(_)) {
            return None;
        }
        while !tokens.is_empty() {
            tokens.expect_char(',').ok()?;
            let option = tokens.expect_ident().ok()?;
            tokens.expect_char('=').ok()?;
            match option.sym.as_str() {
                "args" => {
                    let (args, _) = tokens.expect_subtree().ok()?;
                    if args.delimiter.kind != DelimiterKind::Bracket {
                        return None;
                    }
                }
                "checked" => {
                    if tokens.expect_ident().ok()?.sym.as_str() != "true" {
                        return None;
                    }
                }
                _ => return None,
            }
        }
        syn::parse_str::<syn::LitStr>(&sql.to_string())
            .ok()
            .map(|literal| Self(literal.value()))
    }

    pub(super) fn text(&self) -> &str {
        &self.0
    }
}
