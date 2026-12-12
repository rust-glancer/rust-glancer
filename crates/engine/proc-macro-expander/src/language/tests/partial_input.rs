use anyhow::Result;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::ExpansionParseKind;
use rg_syntax::{AstNode as _, ast, ast::HasName as _};

use super::utils::{ExpanderFixture, Invocation};
use crate::{ExpanderOutput, ExpanderResult};

/// Apply the template to a fixed owner. These cases vary only the arguments
/// that the selector can read.
fn expand(template: &str, args: &str) -> Result<ExpanderOutput> {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        &format!("macro_rules! example {{ attr($args:tokens) ($s:named_struct) => {template}; }}"),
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
fn check_function(template: &str, args: &str, expected: Option<&str>) {
    let expansion = expand(template, args).unwrap();
    let Ok(ExpanderResult::Rust(syntax)) = expansion.parse(ExpansionParseKind::Items).output else {
        panic!("the template must produce Rust items");
    };
    let actual = syntax
        .parse
        .syntax_node()
        .descendants()
        .find_map(ast::Fn::cast)
        .map(|function| function.name().unwrap().text().to_string());
    assert_eq!(actual.as_deref(), expected, "{template} on {args}");
}

#[test]
fn guards_only_emit_functions_for_proven_conditions() {
    let absence = "let [] = args.entries((skip))";
    let exactly_one = "let [_] = args.entries((skip))";
    let any = "when any { for s in args.entries((skip)) }";
    let none = "when none { for s in args.entries((skip)) }";
    let not_one = "when none { let [_] = args.entries((skip)) }";
    let selected = "let [_] = select {
        for g in args.entries((group($t:tokens)))
        yield g.t.entry(n, (arg = $n:ident))
    }";
    let emits = Some("getter");
    let incomplete = None;

    for (guard, args, expected) in [
        (selected, "group(arg = one)", emits),
        (selected, "group(arg = one), group(@custom)", incomplete),
        (selected, "group(@custom)", incomplete),
        (absence, "unrelated", emits),
        (absence, "@custom, skip", incomplete),
        (absence, "skip, @custom", None),
        (exactly_one, "unrelated, skip", emits),
        (exactly_one, "skip, @custom, skip", incomplete),
        (any, "skip, @custom", emits),
        (any, "@custom, skip", incomplete),
        (none, "unrelated", emits),
        (none, "@custom, skip", incomplete),
        (none, "skip, @custom", None),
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
        ("unrelated", Some("fallback")),
        ("name = chosen, @custom", Some("chosen")),
        ("@custom, name = chosen", None),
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
    check_function(signature, "arg(first)", Some("generated"));
    check_function(signature, args, None);
}

#[test]
fn an_undecidable_argument_skips_only_its_own_read() {
    let result = expand(
        r#"keep reads {
        expr(before);
        expr(call(${args.entry(value,(key = $value:expr))}));
        expr(after);
    }"#,
        "@unfinished",
    )
    .unwrap();
    let reads: Vec<_> = result.reads.iter().map(|r| r.tokens.to_string()).collect();
    assert_eq!(reads, ["before", "after"]);
}
