use anyhow::Result;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::ExpansionParseKind;
use rg_syntax::{AstNode as _, ast, ast::HasName as _};

use super::utils::{ExpanderFixture, Invocation};
use crate::{ExpanderOutput, ExpanderResult};

const INCOMPLETE: &str = "required option scan is incomplete";

/// Apply the template to a fixed owner. These cases vary only the arguments
/// that the selector can read.
fn expand(template: &str, args: &str) -> Result<ExpanderOutput> {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        &format!("macro_rules! example {{ attr($($args:tt)*) ($s:named_struct) => {template}; }}"),
        &[],
    )
    .unwrap();
    Ok(fixture
        .expand(Invocation::Attribute {
            arguments: args,
            owner: "struct Input {}",
        })?
        .expect("the rule matches the fixture's arguments and owner"))
}

#[track_caller]
fn check_function(template: &str, args: &str, expected: Result<Option<&str>, &str>) {
    let actual = expand(template, args)
        .map(|expansion| {
            let Some(ExpanderResult::Rust(syntax)) =
                expansion.parse(ExpansionParseKind::Items).output
            else {
                panic!("the template must produce Rust items");
            };
            syntax
                .parse
                .syntax_node()
                .descendants()
                .find_map(ast::Fn::cast)
                .map(|function| function.name().unwrap().text().to_string())
        })
        .map_err(|error| error.to_string());
    assert_eq!(
        actual
            .as_ref()
            .map(Option::as_deref)
            .map_err(String::as_str),
        expected,
        "{template} on {args}"
    );
}

#[test]
fn guards_only_emit_functions_for_proven_conditions() {
    let absence = "let [] = args.entries((skip))";
    let exactly_one = "let [_] = args.entries((skip))";
    let any = "when any { for s in args.entries((skip)) }";
    let none = "when none { for s in args.entries((skip)) }";
    let not_one = "when none { let [_] = args.entries((skip)) }";
    let emits = Ok(Some("getter"));
    let incomplete = Err(INCOMPLETE);

    for (guard, args, expected) in [
        (absence, "unrelated", emits),
        (absence, "@custom, skip", incomplete),
        (absence, "skip, @custom", Ok(None)),
        (exactly_one, "unrelated, skip", emits),
        (exactly_one, "skip, @custom, skip", incomplete),
        (any, "skip, @custom", emits),
        (any, "@custom, skip", incomplete),
        (none, "unrelated", emits),
        (none, "@custom, skip", incomplete),
        (none, "skip, @custom", Ok(None)),
        (not_one, "@custom, skip", incomplete),
        (not_one, "skip, skip, @custom", emits),
    ] {
        let template = format!("{{ $s ${{{guard} {{ fn getter() {{}} }} }} }}");
        check_function(&template, args, expected);
    }
}

#[test]
fn first_entry_only_uses_the_default_after_a_complete_scan() {
    let template = r#"{ $s
        ${let name = match args.entry(n, (name = $n:ident)) {
            ($found:ident) => { $found };
            _ => { fallback };
        } { fn $name() {} }}
    }"#;
    for (args, expected) in [
        ("unrelated", Ok(Some("fallback"))),
        ("name = chosen, @custom", Ok(Some("chosen"))),
        ("@custom, name = chosen", Err(INCOMPLETE)),
    ] {
        check_function(template, args, expected);
    }
}

#[test]
fn incomplete_scans_preserve_independent_reads_without_shortening_generated_rust() {
    let args = "arg(first), @custom, arg(second)";
    let template = r#"{ $s } reads {
        ${for a in args.entries((arg($p:ident))) { parameter(${a.p}); }}
        ${let [] = args.entries((skip)) { parameter(fallback); }}
    }"#;
    let expansion = expand(template, args).unwrap();
    let reads: Vec<_> = expansion
        .reads
        .iter()
        .map(|r| r.tokens.to_string())
        .collect();
    assert_eq!(reads, ["first"]);

    let signature = r#"{ $s
        fn generated(${for a in args.entries((arg($p:ident))) sep(,) { ${a.p}: u8 }}) {}
    }"#;
    check_function(signature, "arg(first)", Ok(Some("generated")));
    check_function(signature, args, Err(INCOMPLETE));
}
