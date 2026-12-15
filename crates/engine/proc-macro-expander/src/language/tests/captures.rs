use expect_test::expect;
use rg_ir_model::ProcMacroKind;

use super::utils::{ExpanderFixture, Invocation};

#[test]
fn entries_can_skip_a_long_list_and_retry_a_partial_match() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($args:tokens) => {
        ${for opt in args.entries((alias = $ty:ident), (alias = $ty:ty)) {
            ${opt.ty};
        }}
    };
}
"#,
        &[],
    )
    .unwrap();

    // The first pattern can read `Result`, but only the second one reaches
    // the separator. A lifetime and a group change the parser's token offsets.
    let mut args = "unused, ".repeat(512);
    args.push_str("alias = &'a str, alias = Result<A, B>, alias = (u8, B), alias = Vec<C>,");
    rule.check(
        Invocation::Function(&args),
        expect![[r#"
            output: & 'a str ; Result < A , B > ; (u8 , B) ; Vec < C > ;
        "#]],
    );
}

#[test]
fn entry_reads_work_on_calls_and_optional_attribute_arguments() {
    let call = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($args:tokens) => unknown reads {
        ${for opt in args.entries((value = $v:expr)) { expr(${opt.v}); }}
    };
}
"#,
        &[],
    )
    .unwrap();
    call.check(
        Invocation::Function("ty = Result<A, B>, value = input, value = input, value ="),
        expect![[r#"
            unknown output
            read Expr: input at arguments 27..32
            read Expr: input at arguments 42..47
        "#]],
    );
    call.check(
        Invocation::Function(""),
        expect![[r#"
            unknown output
        "#]],
    );

    let attr = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        r#"
macro_rules! example {
    attr($path:literal $(, $args:tokens)?) ($f:fn_item) => keep {
        ${f.vis} struct ${f.name} {}
    } reads {
        $( ${for opt in args.entries((value = $v:expr)) { expr(${opt.v}); }} )?
    };
}
"#,
        &[],
    )
    .unwrap();
    let invoke = |arguments| Invocation::Attribute {
        arguments,
        owner: "pub fn get() {}",
    };
    attr.check(
        invoke(r#""/", ty = Result<A, B>, value = input"#),
        expect![[r#"
            output: pub struct get {}
            keeps written item
            read Expr: input at arguments 32..37
        "#]],
    );
    // The optional group can be absent or contain just the comma.
    for arguments in [r#""/""#, r#""/","#] {
        attr.check(
            invoke(arguments),
            expect![[r#"
                output: pub struct get {}
                keeps written item
            "#]],
        );
    }
}

#[test]
fn nested_repetitions_keep_the_arguments_of_each_method_together() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($( $method:ident ( $( $arg:ident [ $options:tokens ] ),* ) );*) => {
        $( fn $method( $( $arg: ${options.entry(ty, (type = $ty:ty))} ),* ) {} )*
    } reads {
        $($( ${for opt in options.entries((type = $ty:ty)) { ty(${opt.ty}); }} )*)*
    };
}
"#,
        &[],
    )
    .unwrap();

    fixture.check(
        Invocation::Function("get(a[type = A], b[type = B]); reset(); set(c[type = C])"),
        expect![[r#"
            output: fn get (a : A ,b : B) {} fn reset () {} fn set (c : C) {}
            read Type: A at arguments 13..14
            read Type: B at arguments 26..27
            read Type: C at arguments 53..54
        "#]],
    );
}

#[test]
fn both_templates_accept_a_path_separator() {
    let fixture = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    (plain $( $part:ident ),+) => { $( $part )::+ };
    (structured $( $part:ident ),+) => { $( ${part} )::+ };
}
"#,
        &[],
    )
    .unwrap();

    for input in ["plain a, b", "structured a, b"] {
        fixture.check(
            Invocation::Function(input),
            expect![[r#"
            output: a ::b
        "#]],
        );
    }
}

#[test]
fn invalid_uses_are_diagnosed_before_an_arm_runs() {
    for (kind, arm, message) in [
        (
            ProcMacroKind::FunctionLike,
            "($x:iden) => {}; ($x:tt) => {};",
            "unknown matcher fragment iden",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($a:tokens) => { ${let ($x:iden) = a { $x }} };",
            "unknown matcher fragment iden",
        ),
        (
            ProcMacroKind::Derive,
            "derive() ($d:named_struct) => { ${for f in d.fields when any { for a in f.attrs(skip) } { ${f.nmae} }} };",
            "unknown projection nmae",
        ),
        (
            ProcMacroKind::Derive,
            "derive() ($d:tuple_struct) => { ${for f in d.fields { ${f.name} }} };",
            "invalid projection name",
        ),
        (
            ProcMacroKind::Derive,
            "derive() ($d:named_struct) => {} reads { ${when any { for f in d.fields } { ty(${f.ty}); }} };",
            "unknown expander binding f",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($args:tokens, $v:ident) => {};",
            "must end its group",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($(, $rest:tokens)? end) => {};",
            "must end its group",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($( $name:ident )*) => { ${name} };",
            "needs 1 repetition",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($($name:ident)*) => { $name };",
            "needs 1 repetition",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($a:tokens) => { ${for r in a.entries(($k:ident = $v:ty), (many($($v:ty),*))) match r.head { (many) => { $(${r.v})* }; _ => {}; }} };",
            "incompatible entry field",
        ),
        (
            ProcMacroKind::Derive,
            "derive() ($s:struct_or_enum) => {
                ${for o in s.options(build, (pairs($($x:ident $y:ident),*)), (lists([$($x:ident),*] [$($y:ident),*]))) {
                    $(${o.x} ${o.y})*
                }}
            };",
            "different matcher repetition",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($s:literal) => unknown reads { path_in_string($s, what); };",
            "unknown string path namespace",
        ),
        (
            ProcMacroKind::FunctionLike,
            "($v:ident) => unknown reads { note($v, 1); };",
            "expected a description name",
        ),
        (
            ProcMacroKind::FunctionLike,
            "() => unknown reads { ty(Vec<); };",
            "invalid ty argument",
        ),
        (
            ProcMacroKind::FunctionLike,
            "([$( $a:ident )*] [$( $b:ident )*]) => { $( ${a} $b )* };",
            "different matcher repetition",
        ),
    ] {
        let source = format!("macro_rules! example {{ {arm} }}");
        let error = ExpanderFixture::compile(kind, &source, &[]).unwrap_err();
        assert!(format!("{error:#}").contains(message), "{arm}: {error:#}");
    }
}

#[test]
fn local_repetitions_keep_their_own_indices_and_empty_groups() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($args:tokens) => {
        ${for opt in args.entries((group($($i:ident = $t:ty),*))) {
            $( ${index()} ${opt.i} : ${opt.t} ; )*
        }}
        ${let ($(group($($name:ident = $ty:ty),*)),*) = args {
            ${count($name, 1)} $( ${count($name)} [$(${ignore($name)} ${index(1)}),*] )*
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Function("group(a = A, b = B), group(), group(c = C, d = D)"),
        expect![[r#"
            output: 0 a : A ; 1 b : B ; 0 c : C ; 1 d : D ; 4 2 [0 ,0] 0 [] 2 [2 ,2]
        "#]],
    );
}

#[test]
fn matching_a_literal_entry_head_distinguishes_the_field_shapes() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($args:tokens) => {
        ${for opt in args.entries((one($t:ty)), (many($($t:ty),*))) match opt.head {
            (one) => { ${opt.t} };
            (many) => { $( ${opt.t} )* };
            _ => {};
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Function("one(A), many(B, C)"),
        expect![[r#"
            output: A B C
        "#]],
    );
}

#[test]
fn interpolating_through_a_local_preserves_rust_grouping_and_source_locations() {
    let expand = |body: &str| {
        let source = format!(
            "macro_rules! example {{ ($e:expr, $p:path $(, $name:ident)?) => {{ {body} }}; }}"
        );
        let rule = ExpanderFixture::compile(ProcMacroKind::FunctionLike, &source, &[]).unwrap();
        let result = rule
            .expand(Invocation::Function("a + b, T<u8>, value"))
            .unwrap()
            .unwrap();
        let crate::ExpanderResult::Rust(output) = result.output else {
            panic!("expected Rust")
        };
        output
            .view()
            .token_trees()
            .iter_flat_tokens()
            .collect::<Vec<_>>()
    };
    let direct = expand("$crate::f($e * 2, $p::new() $(, $name)?)");
    let local = expand("${let x = e { $crate::f($x * 2, $p::new() $(, $name)?) }}");
    assert_eq!(direct, local);
}

#[test]
fn a_generated_name_cannot_be_the_target_of_a_note() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($name:ident) => unknown reads {
        ${let generated = { ${concat(prefix_, $name)} } { note($generated, help); }}
    };
}
"#,
        &["help"],
    )
    .unwrap();
    let Err(error) = rule.expand(Invocation::Function("input")) else {
        panic!("expected the generated target to be rejected")
    };
    assert!(
        format!("{error:#}").contains("copied input token"),
        "{error:#}"
    );
}

#[test]
fn diagnostics_identify_the_failing_operation_inside_a_nested_template() {
    let error = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"macro_rules! example {
    () => {};
    ($($x:ident),*) => {
        $( $x ${index()} α ${index(1)} )*
    };
}"#,
        &[],
    )
    .unwrap_err();
    expect!["arm 2 at 4:30: invalid repetition index depth 1"].assert_eq(&error.to_string());
}
