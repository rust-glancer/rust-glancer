use expect_test::expect;
use rg_ir_model::ProcMacroKind;

use super::utils::{ExpanderFixture, Invocation};

#[test]
fn generic_defaults_stay_on_the_declaration_and_bounds_stay_on_the_impl() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($d:named_struct) => {
        struct Mirror ${d.generics.tokens};
        impl ${d.impl_generics} Trait for ${d.name}${d.type_generics}
        where ${for p in d.generics.predicates { $p, }} Self: Clone {}
        ${for p in d.generics.params match p.kind {
            (const) => { const ${p.name}: ${p.ty} = ${p.default}; };
            (type) => { type ${p.name} = ${p.default}; };
            _ => {};
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(Invocation::Derive("struct Wrap<'a, T: Copy = u8, const N: usize = 2> where T: Bound<A, B>, { field: &'a [T; N] }"),expect![[r#"
        output: struct Mirror < 'a , T : Copy = u8 , const N : usize = 2 > ; impl < 'a , T : Copy , const N : usize > Trait for Wrap < 'a , T , N > where T : Bound < A , B >, Self : Clone {} type T = u8 ; const N : usize = 2 ;
    "#]]);
}

#[test]
fn a_wrapper_can_copy_the_parameters_and_body_without_matching_the_signature_again() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        r#"
macro_rules! example {
    attr() ($f:fn_item) => {
        ${let (async) = f.qualifiers let () = f.receiver {
            ${f.vis} fn ${f.name}${f.generics.tokens}${f.params_tokens}
            ${f.return_clause} ${f.where_clause} ${f.body}
        }}
    } reads {
        ${for p in f.params { ty(${p.ty}); }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Attribute {
            arguments: "",
            owner: "pub async fn run<T>((a, b): (T, T), x: Input) -> T where T: Copy { a }",
        },
        expect![[r#"
            output: pub fn run < T >((a , b) :(T , T) , x : Input) -> T where T : Copy {a}
            read Type: (T , T)
            read Type: Input at item 39..44
        "#]],
    );
    rule.check(
        Invocation::Attribute {
            arguments: "",
            owner: "fn sync() {}",
        },
        expect![[r#"
            empty output
            keeps written item
        "#]],
    );
}

#[test]
fn traits_and_impls_expose_members_in_source_order() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Attribute,
        r#"
macro_rules! example {
    attr() ($t:trait_item) => keep {
        ${when none {
              for m in t.members
              let (method) = m.kind
              when none { let (&self) = m.receiver }
          } {
              trait Wrapper: ${t.supertraits} {
                  ${for m in t.members match m.kind {
                      (method) => { ${m.signature}; };
                      (const) => { const ${m.name}: ${m.ty}; };
                      _ => { $m };
                  }}
              }
          }}
    };
    attr() ($i:impl_item) => keep {
        impl ${i.trait_path} for ${i.self_ty} {
            ${for m in i.members let (method) = m.kind { ${m.signature} ${m.body} }}
        }
    };
}
"#,
        &[],
    )
    .unwrap();
    for (owner, expected) in [
        (
            "trait Label: Base { type Text; fn label(&self) -> Self::Text; const WIDTH: u32; }",
            expect![[r#"
                output: trait Wrapper : Base {type Text ; fn label (& self) -> Self :: Text ; const WIDTH : u32 ;}
                keeps written item
            "#]],
        ),
        (
            "trait Label { fn label(self); }",
            expect![[r#"
            empty output
            keeps written item
        "#]],
        ),
        (
            "impl Label for Item { fn label(&self) { work(); } }",
            expect![[r#"
                output: impl Label for Item {fn label (& self) {work () ;}}
                keeps written item
            "#]],
        ),
    ] {
        rule.check(
            Invocation::Attribute {
                arguments: "",
                owner,
            },
            expected,
        );
    }
}

#[test]
fn generated_names_use_the_same_pieces_with_and_without_a_selector() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::FunctionLike,
        r#"
macro_rules! example {
    ($v:ident, $field:ident, $suffix:literal) => {
        ${concat(is_, ${snake_case(v)})} ${upper_camel_case(field)}
        ${concat(_, $field, $suffix, 2)}
    };
    ($args:tokens) => {
        ${for field in args.entries(($id:ident)) {
            ${concat(set_, ${field.id})} ${snake_case(field.id)}
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Function("XMLHttpRequest, user_id, \"Value\""),
        expect![[r#"
            output: is_xml_http_request UserId _user_idValue2
        "#]],
    );
    rule.check(
        Invocation::Function("r#type, abc123Def456"),
        expect![[r#"
        output: set_type r#type set_abc123Def456 abc123_def456
    "#]],
    );
}

#[test]
fn added_generics_surround_the_written_parameters_and_keep_nested_commas() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($s:struct_or_enum) => {
        impl ${s.impl_generics('view, V: Pair<A, B>, const M: usize)}
            Trait for View${s.type_generics('view, V, M)}
            ${s.where_clause(${s.ty}: Into<V>,)} {}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Derive("struct Wrap<'a, T: Clone = u8, const N: usize = 3>(&'a [T; N]) where T: Pair<A, B>, T: Send;"),
        expect![[r#"
            output: impl < 'view , 'a , T : Clone , const N : usize , V : Pair < A , B >, const M : usize > Trait for View < 'view , 'a , T , N , V , M > where Wrap < 'a , T , N > : Into < V >, T : Pair < A , B >, T : Send {}
        "#]],
    );
    rule.check(Invocation::Derive("struct Empty;"), expect![[r#"
        output: impl < 'view , V : Pair < A , B >, const M : usize > Trait for View < 'view , V , M > where Empty : Into < V >, {}
    "#]]);
}

#[test]
fn empty_and_incomplete_header_additions_have_different_effects() {
    let rule = ExpanderFixture::compile(
        ProcMacroKind::Derive,
        r#"
macro_rules! example {
    derive() ($s:struct_or_enum) => {
        ${let extra = { ${when any s.fields { U }} }
          let bounds = s.where_clause(${for f in s.fields { ${f.ty}: Copy, }}) {
            impl ${s.impl_generics($extra)} Trait for ${s.ty} $bounds {}
        }}
    };
}
"#,
        &[],
    )
    .unwrap();
    rule.check(
        Invocation::Derive("struct Unit;"),
        expect![[r#"
        output: impl Trait for Unit {}
    "#]],
    );
    rule.check(
        Invocation::Derive("enum E<T> where T: Copy { A(T) }"),
        expect![[r#"
            output: impl < T > Trait for E < T > where T : Copy {}
        "#]],
    );
    for input in [
        "struct Broken { first: T, last: }",
        "struct Broken<T>(T) where T: Pair<;",
    ] {
        rule.check(
            Invocation::Derive(input),
            expect![[r#"
            empty output
        "#]],
        );
    }
}
