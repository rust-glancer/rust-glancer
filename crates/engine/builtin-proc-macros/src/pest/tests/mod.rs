use std::{path::Path, sync::Arc};

use quote::{ToTokens as _, quote};
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax};
use rg_syntax::{AstNode as _, Edition, SourceFile};
use rg_tt::{span::ExpanderInputSource, syntax_bridge::syntax_range_to_token_tree};
use syn::{Item, ext::IdentExt as _};

use super::expand;

const PACKAGE: &str = "/workspace/member";

fn parser_output(
    declaration: &str,
    read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
) -> Option<syn::File> {
    let file = SourceFile::parse(declaration, Edition::CURRENT)
        .ok()
        .unwrap();
    let node = file.syntax();
    let source = ExpanderInputSource::new(0, 0, 0, Edition::CURRENT);
    let site = source.span(node.text_range());
    let input =
        syntax_range_to_token_tree(node, node.text_range(), site, |range| source.span(range))
            .expect("the parser declaration can be captured");
    let output = expand(&input, site, Path::new(PACKAGE), read).unwrap()?;
    let (syntax, _) = ExpansionSyntax::parse_token_tree(&output, ExpansionParseKind::Items);
    assert!(syntax.parse_errors().is_empty());
    Some(syn::parse_str(&syntax.syntax_node().text().to_string()).unwrap())
}

#[test]
fn parser_mixes_grammar_fragments_and_preserves_its_rust_signature() {
    let mut reads = Vec::new();
    let package = Path::new(PACKAGE);
    let root = package.join("root.pest");
    let tokens = package.join("tokens.pest");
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
            reads.push(path.to_path_buf());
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
    assert_eq!(reads, [root, tokens, legacy_tokens]);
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
        assert!(output.is_none(), "{grammar}");
    }
}
