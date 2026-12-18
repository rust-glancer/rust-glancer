use expect_test::expect;
use rg_ir_model::ProcMacroKind;
use rg_macro_expand::expander_limits::ExpansionLimit;

use super::utils::{ExpanderFixture, Invocation};
use crate::AttributeEffect;

#[test]
fn attribute_guards_choose_once_and_share_reads_even_when_undecided() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        r#"
macro_rules! example {
    attr($args:tokens) ($d:named_struct) => match {
        when any args.entries((rename)) => { struct ${args.entry(n, (name = $n:ident))}; };
        when any args.entries((mock)) => { struct Mock; };
        when any args.entries((emit = false)) => remove;
        _ => keep { impl ${d.name} {} };
    } reads {
        ${for opt in args.entries((emit = $value:literal)) { note(${opt.head}, emit); }}
    };
}
"#,
        &["emit"],
    )
    .unwrap();
    let invoke = |arguments| Invocation::Attribute {
        arguments,
        owner: "struct Item {}",
    };
    for (args, effect) in [
        ("emit = false", AttributeEffect::Remove),
        ("emit = false, mock", AttributeEffect::Replace),
        ("rename, @custom", AttributeEffect::Keep),
        ("mock, @custom", AttributeEffect::Keep),
        ("emit = false, @custom", AttributeEffect::Keep),
        ("@custom", AttributeEffect::Keep),
    ] {
        let result = fixture.expand(invoke(args)).unwrap().unwrap();
        assert_eq!(result.attribute, Some(effect), "{args}");
    }
    fixture.check(
        invoke("emit = false"),
        expect![[r#"
            empty output
            note emit at arguments 0..4
        "#]],
    );
    fixture.check(
        invoke("emit = false, @custom"),
        expect![[r#"
            empty output
            keeps written item
            note emit at arguments 0..4
        "#]],
    );
    fixture.check(
        invoke("emit = true"),
        expect![[r#"
            output: impl Item {}
            keeps written item
            note emit at arguments 0..4
        "#]],
    );
}

#[test]
fn a_pattern_branch_can_bind_its_own_tokens_but_reads_use_the_original_scope() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        r#"
macro_rules! example {
    attr($name:ident, $mode:tokens) ($f:item) => match mode {
        (add $name:ident) => keep { struct $name; };
        (off) => remove;
        _ => keep;
    } reads { ty($name); };
}
"#,
        &[],
    )
    .unwrap();
    fixture.check(
        Invocation::Attribute {
            arguments: "Original, add Extra",
            owner: "struct Original;",
        },
        expect![[r#"
            output: struct Extra ;
            keeps written item
            read Type: Original at arguments 0..8
        "#]],
    );
}

#[test]
fn filters_and_bindings_keep_nodes_selections_and_computed_tokens_distinct() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($s:named_struct) => {
        ${let fields = s.fields
          let builder = { ${concat(${s.name}, Builder)} }
          {
            struct $builder;
            impl $builder {
                ${for f in fields
                  let field = f
                  when none field.attrs(skip)
                  let (Option<$inner:ty>) = field.ty
                  { fn ${field.name}() -> $inner { todo!() } }}
                ${when any { for f in fields when any f.attrs(skip) } { fn skipped() {} }}
            }
          }}
    };
}
"#,
        &[],
    )
    .unwrap();
    fixture.check(
        Invocation::Derive("struct Data { a: Option<u8>, b: bool, #[skip] c: Option<u32> }"),
        expect![[r#"
            output: struct DataBuilder ; impl DataBuilder {fn a () -> u8 {todo ! ()} fn skipped () {}}
        "#]],
    );
}

#[test]
fn terminal_matches_keep_independent_reads_on_incomplete_input() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($args:tokens) => unknown reads {
        ${for opt in args.entries((value = $v:ident)) match opt.v {
            (skip) => {};
            ($v:ident) => { expr($v); };
            _ => {};
        }}
        ${match args.entry(t, (ty = $t:ty)) {
            () => { ty(Default); };
            ($t:ty) => { ty($t); };
            _ => {};
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    fixture.check(
        Invocation::Function("value = skip, value = input, @custom"),
        expect![[r#"
            unknown output
            read Expr: input at arguments 22..27
        "#]],
    );
    fixture.check(
        Invocation::Function("value = input"),
        expect![[r#"
            unknown output
            read Expr: input at arguments 8..13
            read Type: Default
        "#]],
    );
}

#[test]
fn retaining_a_new_list_of_siblings_per_field_respects_the_work_limit() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($d:tuple_struct) => {
        ${for f in d.fields let siblings = f.parent.fields when any siblings { () }}
    };
}
"#,
        &[],
    )
    .unwrap();
    let input = format!("struct Wide({});", "u8,".repeat(300));
    let Err(error) = fixture.expand(Invocation::Derive(&input)) else {
        panic!("expected the repeated field scans to exhaust the work limit");
    };
    assert_eq!(
        error.downcast_ref::<ExpansionLimit>(),
        Some(&ExpansionLimit::Work)
    );
}

#[test]
fn all_branches_are_checked_and_branch_captures_are_local() {
    for (body, message) in [
        (
            "match args { (add $n:ident) => keep; _ => keep { struct $n; }; }",
            "unknown expander binding n",
        ),
        (
            "match args { (add $n:ident) => keep; _ => keep; } reads { ty($n); }",
            "unknown expander binding n",
        ),
        (
            "match { when any { for f in d.fields } => keep { fn ${f.name}() {} }; _ => keep; }",
            "unknown expander binding f",
        ),
        (
            "match args { (off) => remove; }",
            "expected a final default arm",
        ),
        ("match args { _ => {}; }", "use remove"),
        ("{}", "use remove"),
        (
            "match { when any d.name => remove; _ => keep; }",
            "expected a selection",
        ),
    ] {
        let source = format!(
            "macro_rules! example {{ attr(off) ($f:item) => remove; attr($args:tokens) ($d:named_struct) => {body}; }}"
        );
        let error = ExpanderFixture::compile(ProcMacroKind::Attribute, &source, &[]).unwrap_err();
        assert!(
            error.to_string().contains("arm 2") && error.to_string().contains(message),
            "{body}: {error:#}"
        );
    }
}
