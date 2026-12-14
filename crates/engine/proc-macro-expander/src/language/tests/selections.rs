use expect_test::expect;
use rg_ir_model::ProcMacroKind;

use super::utils::{ExpanderFixture, Invocation};

#[test]
fn selected_fields_keep_their_attributes_and_their_order() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($s:named_struct) => {
        ${let fields = select {
              for f in s.fields
              when none f.attrs(skip)
              yield f
          }
          let [key] = select {
              for f in fields
              when any f.attrs(key)
              yield f
          } {
              type Key = ${key.ty};
              type Values = (${for f in fields sep(,) { ${f.ty} }});
          }}
    };
}
"#,
        &[],
    )
    .unwrap();
    fixture.check(
        Invocation::Derive("struct Data { z: bool, #[skip] #[key] a: u8, #[key] y: Vec<u32> }"),
        expect![[r#"
            output: type Key = Vec < u32 >; type Values = (bool , Vec < u32 >) ;
        "#]],
    );
    fixture.check(
        Invocation::Derive("struct Data { #[key] a: u8, #[key] b: u8 }"),
        expect![[r#"
            empty output
        "#]],
    );
}

#[test]
fn duplicate_reads_survive_an_incomplete_selection() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($args:tokens) => unknown reads {
        ${let values = select {
              for group in args.entries((group($opts:tokens)))
              for opt in group.opts.entries((value = $v:ident))
              yield opt
          } {
              ${for item in values { expr(${item.v}); }}
              ${when any values { ty(Present); }}
              ${when none values { ty(Absent); }}
              ${let [one] = values { ty(Unique); }}
          }}
    };
}
"#,
        &[],
    )
    .unwrap();
    fixture.check(
        Invocation::Function("group(value = a, value = a), group(value = b), @unfinished"),
        expect![[r#"
            unknown output
            read Expr: a at arguments 14..15
            read Expr: a at arguments 25..26
            read Expr: b at arguments 43..44
            read Type: Present
        "#]],
    );
    fixture.check(
        Invocation::Function("group(value = a, @unfinished)"),
        expect![[r#"
            unknown output
            read Expr: a at arguments 14..15
            read Type: Present
        "#]],
    );
    fixture.check(
        Invocation::Function("group(@unfinished)"),
        expect![[r#"
            unknown output
        "#]],
    );
}

#[test]
fn yield_checks_the_item_type_and_keeps_its_bindings_local() {
    for (body, error) in [
        (
            "let xs = select { for f in s.fields yield missing } {}",
            "unknown expander binding missing",
        ),
        (
            "let xs = select { for f in s.fields yield f } { ${f.ty} }",
            "unknown expander binding f",
        ),
        (
            "let xs = select { for f in s.fields yield f.attrs(key) } {}",
            "yield expects one value",
        ),
        ("let xs = select { for f in s.fields f } {}", "yield"),
        (
            "let xs = select { for f in s.fields yield f } { $xs }",
            "expected Rust tokens",
        ),
    ] {
        let rules =
            format!("macro_rules! example {{ derive() ($s:named_struct) => {{ ${{{body}}} }}; }}");
        let actual = ExpanderFixture::compile(ProcMacroKind::Derive, &rules, &[]).unwrap_err();
        assert!(format!("{actual:#}").contains(error), "{body}: {actual:#}");
    }
}

#[test]
fn option_alternatives_can_repeat_the_same_field_in_different_positions() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($s:struct_or_enum) => {
        ${for opt in s.options(build, (add($($n:ident),*)), (more([$($flag:ident),*] $($n:ident),*))) {
            $(fn ${opt.n}() {})*
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Derive("#[build(add(a), more([fast] b, c))] struct S;"),
        expect!["output: fn a () {} fn b () {} fn c () {}\n"],
    );
}

#[test]
fn option_alternatives_match_once_per_entry_and_expose_common_captures() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($s:struct_or_enum) => {
        ${when any s.options(build, (default), (default = $expr:expr))
          for opt in s.options(build, methods, (name = $method:ident), ($key:ident = $method:ident)) {
              fn ${opt.method}() {}
          }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Derive("#[build(default, methods(name = first, alias = second))] struct S;"),
        expect![[r#"
            output: fn first () {} fn second () {}
        "#]],
    );
}
