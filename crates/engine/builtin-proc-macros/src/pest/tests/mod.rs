use std::{path::Path, sync::Arc};

use quote::{ToTokens as _, quote};
use syn::{Item, ext::IdentExt as _};

use super::expand;
use crate::BuiltinError;

const PACKAGE: &str = "/workspace/member";

fn parser_output(
    declaration: &str,
    read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
) -> Result<syn::File, BuiltinError> {
    let output = expand(declaration, Path::new(PACKAGE), read)?;
    Ok(syn::parse2(output).unwrap())
}

#[test]
fn parser_mixes_grammar_fragments_and_preserves_its_rust_signature() {
    let package = Path::new(PACKAGE);
    let root = package.join("root.pest");
    let legacy_tokens = package.join("src/tokens.pest");
    let output = parser_output(
        r##"
        #[grammar = "root.pest"]
        #[grammar = "tokens.pest"]
        #[grammar_inline = r#"word = { token ~ EOI }"#]
        #[non_exhaustive]
        struct Words<T>(T) where T: Copy;
        "##,
        |path| {
            Ok(if path == root {
                Some(Arc::from("//! Word grammar\n"))
            } else if path == legacy_tokens {
                Some(Arc::from("/// A letter.\ntoken = { ASCII_ALPHA }\n"))
            } else {
                None
            })
        },
    )
    .expect("the grammar contributes Rust declarations");
    let variants = output
        .items
        .iter()
        .find_map(|item| match item {
            Item::Enum(item) if item.ident == "Rule" => Some(item),
            _ => None,
        })
        .expect("generated Rule enum");
    assert!(
        variants
            .attrs
            .iter()
            .any(|attr| attr.path().is_ident("non_exhaustive"))
    );
    assert_eq!(
        variants
            .variants
            .iter()
            .map(|variant| variant.ident.unraw().to_string())
            .collect::<Vec<_>>(),
        ["EOI", "token", "word"]
    );
    assert!(
        variants
            .attrs
            .iter()
            .any(|attr| attr.to_token_stream().to_string().contains("Word grammar"))
    );

    let parser_impl = output
        .items
        .iter()
        .find_map(|item| match item {
            Item::Impl(item) if item.trait_.is_some() => Some(item),
            _ => None,
        })
        .expect("generated Parser implementation");
    assert_eq!(
        parser_impl.self_ty.to_token_stream().to_string(),
        quote!(Words<T>).to_string()
    );
    assert_eq!(
        parser_impl
            .generics
            .where_clause
            .to_token_stream()
            .to_string(),
        quote!(where T: Copy).to_string()
    );
}

#[test]
fn invalid_grammars_leave_the_registry_rule_in_charge() {
    for grammar in [
        "word = {",
        "word = { missing }",
        "word = { ANY } word = { SOI }",
    ] {
        let source = format!("#[grammar_inline = {grammar:?}] struct Words;");
        let output = parser_output(&source, |_| panic!("inline grammar should not read files"));
        assert!(
            matches!(output, Err(BuiltinError::Unsupported)),
            "{grammar}"
        );
    }
}
