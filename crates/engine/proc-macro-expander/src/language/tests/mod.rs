use expect_test::expect;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::expander_limits::MAX_TOKENS;

use self::utils::{ExpanderFixture, Invocation};

mod captures;
mod choices;
mod partial_input;
mod selections;
mod utils;
mod views;

#[test]
fn the_first_arm_that_consumes_the_whole_input_wins() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    (key) => { 1 };
    ($key:ident) => { 2 };
    ($key:ident, $value:literal) => { $value };
}
"#,
        &[],
    )
    .unwrap();

    fixture.check(
        Invocation::Function("key"),
        expect![[r#"
        output: 1
    "#]],
    );
    fixture.check(
        Invocation::Function("key, 37"),
        expect![[r#"
        output: 37
    "#]],
    );
}

#[test]
fn a_match_can_produce_empty_or_unknown_output() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    (empty) => {};
    (bind($value:ident)) => unknown reads { expr($value); };
    (bind($value:ident)) => { 0 };
}
"#,
        &[],
    )
    .unwrap();

    fixture.check(
        Invocation::Function("other"),
        expect![[r#"
        no match
    "#]],
    );
    fixture.check(
        Invocation::Function("empty"),
        expect![[r#"
        empty output
    "#]],
    );
    fixture.check(
        Invocation::Function("bind(value)"),
        expect![[r#"
        unknown output
        read Expr: value at arguments 5..10
    "#]],
    );
}

#[test]
fn an_undeclared_note_fails_before_any_invocation() {
    let error = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($value:ident) => unknown reads { note($value, missing); };
    ($value:ident) => { 0 };
}
"#,
        &[],
    )
    .unwrap_err();
    assert!(
        format!("{error:#}").contains("unknown description missing"),
        "{error:#}"
    );
}

#[test]
fn structured_rules_attach_reads_and_notes_to_the_selected_option() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($item:named_struct) => {
        ${for f in item.fields let [option] = f.options(decode, group, (path = $path:literal)) {
            fn ${f.name}() -> &'static str { ${option.path} }
        }}
    } reads {
        ${for f in item.fields let [option] = f.options(decode, group, (path = $path:literal)) {
            path_in_string(${option.path}, module);
            note(${option.path}, codec, crate::codec);
        }}
    };
}
"#,
        &["codec"],
    )
    .unwrap();

    // Both options have the same spelling. Only the one inside group is selected.
    fixture.check(
        Invocation::Derive(
            r#"struct Input {
    #[decode(path = "codec", group(path = "codec"))]
    value: u8,
}"#,
        ),
        expect![[r#"
            output: fn value () -> &'static str {"codec"}
            read ModulePath: "codec" at item 57..64
            note codec at item 57..64 -> crate :: codec
        "#]],
    );
}

#[test]
fn the_token_limit_applies_across_arms() {
    // Each arm also has two groups, two punctuation tokens in `=>` and a semicolon.
    let body = "x ".repeat(MAX_TOKENS / 2 - 5);
    let compile = |extra: &str| {
        let rules =
            format!("macro_rules! example {{ () => {{ {body} }}; () => {{ {body}{extra} }}; }}");
        ExpanderFixture::compile(ProcMacroKind::FunctionLike, &rules, &[])
    };
    compile("").unwrap();
    let error = compile("x").unwrap_err();
    assert!(
        error.to_string().contains("expander token limit exceeded"),
        "{error:#}"
    );
}

#[test]
fn invalid_rule_headers_are_rejected() {
    for (kind, rule, diagnostic) in [
        (
            ProcMacroKind::Derive,
            "macro_rules! example { derive() ($s:struct_or_enum) => { ${s.where_clause($missing: Copy)} }; }",
            "unknown expander binding missing",
        ),
        (
            ProcMacroKind::Derive,
            "macro_rules! example { derive() ($s:struct_or_enum) => { ${for o in s.options(key, (a), (b = $v:expr)) { ${o.v} }} }; }",
            "unknown match capture o.v",
        ),
        (
            ProcMacroKind::FunctionLike,
            "macro_rules! other { () => { 1 }; }",
            "expected macro_rules! example",
        ),
        (
            ProcMacroKind::Derive,
            "macro_rules! example { () => { 1 }; }",
            "arm kind differs from manifest",
        ),
        (
            ProcMacroKind::Derive,
            "macro_rules! example { derive(flag) ($item:item) => {}; }",
            "derive takes no arguments",
        ),
        (
            ProcMacroKind::Attribute,
            "macro_rules! example { attr() ($item:item) => unknown; }",
            "expected an output template",
        ),
        (
            ProcMacroKind::Attribute,
            "macro_rules! example { attr() ($item:item) => opaque(u16); }",
            "expected an output template",
        ),
        (
            ProcMacroKind::FunctionLike,
            "macro_rules! example { () => opaque(); }",
            "opaque output needs a type",
        ),
    ] {
        let error = ExpanderFixture::compile(kind, rule, &[]).unwrap_err();
        assert!(error.to_string().contains(diagnostic), "{rule}: {error:#}");
    }
}
