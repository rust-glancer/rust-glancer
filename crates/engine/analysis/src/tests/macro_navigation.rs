use expect_test::expect;

use super::utils::{
    AnalysisQuery, ReferenceQuery, check_analysis, check_analysis_queries,
    check_analysis_queries_with_fake_sysroot, check_analysis_with_fake_sysroot,
};

const FIXTURE: &str = r#"
//- /src/lib.rs crate:macro_navigation
pub struct User { pub id: u32 }
impl User {
    /// Account identifier.
    pub fn id(&self) -> u32 { self.id }
}
pub fn make_user() -> User { User { id: 1 } }

macro_rules! inner { ($value:expr) => { $value }; }
macro_rules! outer { ($value:expr) => { inner!($value) }; }
macro_rules! invoke { ($value:expr, $member:ident) => { $value.$member() }; }
macro_rules! duplicate { ($value:expr) => { ($value, $value) }; }
macro_rules! inner_type { ($ty:ty) => { $ty }; }
macro_rules! outer_type { ($ty:ty) => { inner_type!($ty) }; }
macro_rules! bind { ($name:ident) => { $name }; }

pub fn demo(user: User) {
    let _ = outer!($local$user);
    let _ = outer!(user.$method$id());
    let _ = outer!(user.$field$id);
    let _ = outer!($function$make_user());
    let _ = outer!($qualifier$crate::$qualified$make_user());
    let _ = outer!(User { $record$id: 1 });
    let _ = invoke!(user, $member$id);
    let _ = duplicate!(user.$repeated$id());
    let _ = outer!($nested$inner!(user));
    let _: outer_type!($type$User);
    let bind!($binding$captured) = user;
    let _ = outer!($bound_use$captured.id);
}

pub struct First;
pub struct Second;
impl First { pub fn $first$run(&self) -> u32 { 1 } }
impl Second { pub fn $second$run(&self) -> u32 { 2 } }
macro_rules! both { ($member:ident) => { (First.$member(), Second.$member()) }; }
pub fn repeated_meanings() { let _ = both!($ambiguous$run); }
"#;

#[test]
fn macro_use_extern_crates_supply_body_macros_in_import_order() {
    check_analysis(
        r#"
//- /first/src/lib.rs crate:first root:first
pub struct Packet { pub len: u32 }
#[macro_export]
macro_rules! packet { () => { $crate::Packet { len: 3 } }; }
#[macro_export]
macro_rules! pick { () => { 1u8 }; }

//- /second/src/lib.rs crate:second root:second
#[macro_export]
macro_rules! packet { () => { false }; }
#[macro_export]
macro_rules! pick { () => { 2u16 }; }

//- /app/src/lib.rs crate:app root:app deps:first,second
#[macro_use]
extern crate first;
#[cfg_attr(all(), macro_use(pick))]
#[cfg_attr(any(), macro_use(packet))]
extern crate second as _;

mod nested {
    pub fn read() {
        let value = pac$0ket!(); // goto("unselected name still comes from first").in_lib("app")
        let _ = value.len$0; // ty("field from the defining crate").in_lib("app")
        let cho$0sen = pick!(); // ty("last import wins").in_lib("app")
    }
}

mod explicit {
    use first::pick;
    pub fn read() {
        let cho$0sen = pick!(); // ty("explicit import wins").in_lib("app")
    }
    macro_rules! pick { () => { 42u64 }; }
    pub fn later() {
        let cho$0sen = pick!(); // ty("local shadows explicit import").in_lib("app")
    }
}

mod local {
    pub fn before() {
        let cho$0sen = pick!(); // ty("before the local definition").in_lib("app")
    }
    macro_rules! pick { () => { true }; }
    pub fn read() {
        let cho$0sen = pick!(); // ty("local definition wins").in_lib("app")
    }
}
"#,
        expect![[r#"
            macro packet @ 3:14-3:20 // unselected name still comes from first
            u32 // field from the defining crate
            u16 // last import wins
            u8 // explicit import wins
            u64 // local shadows explicit import
            u16 // before the local definition
            bool // local definition wins
        "#]],
    );
}

#[test]
fn rename_includes_the_selected_macro_use_import() {
    check_analysis(
        r#"
//- /lib/src/lib.rs crate:lib root:lib
#[macro_export]
macro_rules! pick { () => { 1u8 }; }

//- /app/src/lib.rs crate:app root:app deps:lib
#[cfg_attr(any(), macro_use(pick))]
#[cfg_attr(all(), macro_use(pi$0ck))] // goto("active selector").in_lib("app")
extern crate lib as _;
pub fn read() { let _ = pi$0ck!(); } // rename("rename imported macro", "select").in_lib("app")
"#,
        expect![[r#"
            macro pick @ 2:14-2:18 // active selector

            // rename imported macro
            target `pick` @ app/src/lib.rs:4:25-4:29
            `pick` -> `select` @ app/src/lib.rs:2:29-2:33
            `pick` -> `select` @ app/src/lib.rs:4:25-4:29
            `pick` -> `select` @ lib/src/lib.rs:2:14-2:18
        "#]],
    );
}

#[test]
fn macro_use_modules_follow_declaration_order_in_bodies() {
    check_analysis(
        r#"
//- /src/lib.rs crate:macro_use_modules
macro_rules! pick { () => { 1u8 }; }
mod early {
    pub fn read() { let cho$0sen = pick!(); } // ty("earlier sibling")
}

#[macro_use]
mod macros;

pub fn read() {
    let cho$0sen = pick!(); // ty("import in parent")
}
mod late {
    pub fn read() { let cho$0sen = pick!(); } // ty("later sibling")
}

macro_rules! pick { () => { true }; }
pub fn again() { let cho$0sen = pick!(); } // ty("later definition")

//- /src/macros.rs
macro_rules! pi$0ck { () => { 2u16 }; } // references("imported calls", ReferenceQuery::all())
"#,
        expect![[r#"
            u8 // earlier sibling
            u16 // import in parent
            u16 // later sibling
            bool // later definition

            // imported calls
            `pick` @ src/lib.rs:10:18-10:22
            `pick` @ src/lib.rs:13:34-13:38
            `pick` @ src/macros.rs:1:14-1:18
        "#]],
    );
}

#[test]
fn generated_body_sees_a_macro_from_the_same_expansion() {
    check_analysis(
        r#"
//- /src/lib.rs crate:generated
struct Packet { len: u32 }
macro_rules! generate {
    ($field:ident) => {
        macro_rules! packet { () => { Packet { len: 4 } }; }
        pub fn read() -> u32 { packet!().$field }
    };
}
generate!(le$0n); // goto("field in generated function")
"#,
        expect![[r#"
            field len @ 1:17-1:20 // field in generated function
        "#]],
    );
}

#[test]
fn attribute_names_use_the_proc_macro_declaration() {
    // The declarations in the dependency supply Rustdoc and definitions without expander rules.
    check_analysis_queries(
        r#"
//- /macros/src/lib.rs crate:decorators root:macros kind:proc-macro
extern crate proc_macro;

/// Records a call to the annotated item.
#[proc_macro_attribute]
pub fn trace(_attr: proc_macro::TokenStream, item: proc_macro::TokenStream) -> proc_macro::TokenStream { item }

/// Implements the model trait.
#[proc_macro_derive(Model)]
pub fn derive_model(item: proc_macro::TokenStream) -> proc_macro::TokenStream { item }

//- /app/src/lib.rs crate:attribute_app root:app deps:decorators
use decorators as api;

#[api::tra$qualified$ce(opt$argument$ion)]
pub mod nested {
    use decorators::trace as record;

    #[rustc_builtin_macro]
    macro_rules! include { ($path:literal) => {}; }
    include!("included.rs");

    #[rec$alias$ord]
    pub fn run() {}

    pub fn outer() {
        use decorators::trace as local_record;

        #[cfg_attr(all(), local_rec$local$ord)]
        fn inner() {}

        mod local_module {
            use decorators::trace as react;

            #[re$module$act]
            pub fn run() {}
        }
    }
}

#[derive(Debug, api::Mo$qualified_derive$del)]
struct Record;

use decorators::Model as Renamed;
#[cfg_attr(all(), derive(Ren$alias_derive$amed))]
struct Other;

//- /app/src/included.rs
#[rec$included$ord]
pub fn included() {}
"#,
        &[
            AnalysisQuery::hover("qualified attribute", "qualified").in_lib("attribute_app"),
            AnalysisQuery::goto("qualified attribute", "qualified").in_lib("attribute_app"),
            AnalysisQuery::hover("aliased attribute", "alias").in_lib("attribute_app"),
            AnalysisQuery::goto("aliased attribute", "alias").in_lib("attribute_app"),
            AnalysisQuery::goto("block-local alias", "local").in_lib("attribute_app"),
            AnalysisQuery::goto("alias in a block-local module", "module").in_lib("attribute_app"),
            AnalysisQuery::goto("alias in an included file", "included").in_lib("attribute_app"),
            AnalysisQuery::hover("attribute argument", "argument").in_lib("attribute_app"),
            AnalysisQuery::hover("qualified derive", "qualified_derive").in_lib("attribute_app"),
            AnalysisQuery::goto("aliased derive", "alias_derive").in_lib("attribute_app"),
        ],
        expect![[r#"
            // qualified attribute
            range: 3:8-3:13
            block:
              kind: macro
              path: decorators::trace
              signature:
                macro_definition trace
              docs:
                Records a call to the annotated item.

            macro trace @ 5:8-5:13 // qualified attribute

            // aliased attribute
            range: 11:7-11:13
            block:
              kind: macro
              path: decorators::trace
              signature:
                macro_definition trace
              docs:
                Records a call to the annotated item.

            macro trace @ 5:8-5:13 // aliased attribute
            macro trace @ 5:8-5:13 // block-local alias
            macro trace @ 5:8-5:13 // alias in a block-local module
            macro trace @ 5:8-5:13 // alias in an included file
            <none> // attribute argument

            // qualified derive
            range: 29:22-29:27
            block:
              kind: macro
              path: decorators::Model
              signature:
                macro_definition Model
              docs:
                Implements the model trait.

            macro Model @ 9:8-9:20 // aliased derive
        "#]],
    );
}

#[test]
fn cfg_select_macro_arguments_keep_original_locations() {
    check_analysis_queries_with_fake_sysroot(
        r#"
//- /src/lib.rs crate:cfg_select_locations
macro_rules! make { ($name:ident) => { pub struct $name; }; }
macro_rules! forward { ($name:ident) => { make!($name); }; }
macro_rules! template { () => { pub struct Template; }; }
cfg_select! {
    true => {
        make!(Copied);
        cfg_select! {
            true => { forward!(Nested); }
        }
        template!();
    }
}
pub fn demo(_: Co$copied$pied, _: Ne$nested$sted, _: Temp$template$late) {}
"#,
        &[
            AnalysisQuery::goto("copied name", "copied").in_lib("cfg_select_locations"),
            AnalysisQuery::references("copied name references", "copied", ReferenceQuery::all())
                .in_lib("cfg_select_locations"),
            AnalysisQuery::goto("nested arm and expansion", "nested")
                .in_lib("cfg_select_locations"),
            AnalysisQuery::references("nested name references", "nested", ReferenceQuery::all())
                .in_lib("cfg_select_locations"),
            AnalysisQuery::goto("template name fallback", "template")
                .in_lib("cfg_select_locations"),
        ],
        expect![[r#"
            struct Copied @ 6:15-6:21 // copied name

            // copied name references
            `Copied` @ cfg_select_locations/src/lib.rs:6:15-6:21
            `Copied` @ cfg_select_locations/src/lib.rs:13:16-13:22

            struct Nested @ 8:32-8:38 // nested arm and expansion

            // nested name references
            `Nested` @ cfg_select_locations/src/lib.rs:8:32-8:38
            `Nested` @ cfg_select_locations/src/lib.rs:13:27-13:33

            struct Template @ 10:9-10:21 // template name fallback
        "#]],
    );
}

#[test]
fn generated_member_navigation_preserves_macro_locations() {
    check_analysis_queries(
        r#"
//- /src/lib.rs crate:generated_members
macro_rules! member {
    ($name:ident) => { fn $name(&self) -> u8 { 1 } };
}
macro_rules! owner {
    ($name:ident, $direct:ident, $nested:ident) => {
        pub struct $name;
        impl $name {
            fn $direct(&self) -> u8 { 1 }
            member!($nested);
        }
    };
}
owner!(Value, direct, nested);
pub trait Service { member!(required); }
pub fn calls<T: Service>(value: Value, service: T) {
    value.di$direct$rect();
    value.nes$nested$ted();
    service.re$trait$quired();
}
"#,
        &[
            AnalysisQuery::goto("method from module expansion", "direct"),
            AnalysisQuery::goto("method from nested member expansion", "nested"),
            AnalysisQuery::goto("method from trait member expansion", "trait"),
        ],
        expect![[r#"
            fn direct @ 13:15-13:21 // method from module expansion
            fn nested @ 13:23-13:29 // method from nested member expansion
            fn required @ 14:29-14:37 // method from trait member expansion
        "#]],
    );
}

#[test]
fn macro_argument_hover_uses_expansion_provenance() {
    check_analysis_queries(
        FIXTURE,
        &[
            AnalysisQuery::hover("local through nested expansion", "local"),
            AnalysisQuery::hover("method through nested expansion", "method"),
            AnalysisQuery::hover("field through nested expansion", "field"),
            AnalysisQuery::hover("function through nested expansion", "function"),
            AnalysisQuery::hover("qualified function", "qualified"),
            AnalysisQuery::hover("record field", "record"),
            AnalysisQuery::hover("member assembled by template", "member"),
            AnalysisQuery::hover("repeated expression", "repeated"),
            AnalysisQuery::hover("nested invocation name", "nested"),
            AnalysisQuery::hover("nested type argument", "type"),
            AnalysisQuery::hover("pattern binding", "binding"),
            AnalysisQuery::hover("use of pattern binding", "bound_use"),
            AnalysisQuery::hover("distinct expansion meanings", "ambiguous"),
        ],
        expect![[r#"
            // local through nested expansion
            range: 17:20-17:24
            block:
              kind: variable
              signature:
                let user: User

            // method through nested expansion
            range: 18:25-18:27
            block:
              kind: method
              path: macro_navigation::User::id
              signature:
                pub fn id(&self) -> u32
              docs:
                Account identifier.

            // field through nested expansion
            range: 19:25-19:27
            block:
              kind: field
              path: macro_navigation::User
              signature:
                pub id: u32

            // function through nested expansion
            range: 20:20-20:29
            block:
              kind: fn
              path: macro_navigation::make_user
              signature:
                pub fn make_user() -> User

            // qualified function
            range: 21:27-21:36
            block:
              kind: fn
              path: macro_navigation::make_user
              signature:
                pub fn make_user() -> User

            // record field
            range: 22:27-22:29
            block:
              kind: field
              path: macro_navigation::User
              signature:
                pub id: u32

            // member assembled by template
            range: 23:27-23:29
            block:
              kind: method
              path: macro_navigation::User::id
              signature:
                pub fn id(&self) -> u32
              docs:
                Account identifier.

            // repeated expression
            range: 24:29-24:31
            block:
              kind: method
              path: macro_navigation::User::id
              signature:
                pub fn id(&self) -> u32
              docs:
                Account identifier.

            // nested invocation name
            range: 25:20-25:25
            block:
              kind: macro
              path: macro_navigation::inner
              signature:
                macro_definition inner

            // nested type argument
            range: 26:24-26:28
            block:
              kind: struct
              path: macro_navigation::User
              signature:
                pub struct User {
                    pub id: u32,
                }

            // pattern binding
            range: 27:15-27:23
            block:
              kind: variable
              signature:
                let captured: User

            // use of pattern binding
            range: 28:20-28:28
            block:
              kind: variable
              signature:
                let captured: User

            // distinct expansion meanings
            range: 36:44-36:47
            block:
              kind: method
              path: macro_navigation::First::run
              signature:
                pub fn run(&self) -> u32
            block:
              kind: method
              path: macro_navigation::Second::run
              signature:
                pub fn run(&self) -> u32
        "#]],
    );
}

#[test]
fn macro_argument_goto_uses_expansion_provenance() {
    check_analysis_queries(
        FIXTURE,
        &[
            AnalysisQuery::goto("local through nested expansion", "local"),
            AnalysisQuery::goto("method through nested expansion", "method"),
            AnalysisQuery::goto("field through nested expansion", "field"),
            AnalysisQuery::goto("function through nested expansion", "function"),
            AnalysisQuery::goto("path qualifier", "qualifier"),
            AnalysisQuery::goto("qualified function", "qualified"),
            AnalysisQuery::goto("record field", "record"),
            AnalysisQuery::goto("member assembled by template", "member"),
            AnalysisQuery::goto("repeated expression", "repeated"),
            AnalysisQuery::goto("nested invocation name", "nested"),
            AnalysisQuery::goto("nested type argument", "type"),
            AnalysisQuery::goto("pattern binding", "binding"),
            AnalysisQuery::goto("use of pattern binding", "bound_use"),
            AnalysisQuery::goto("distinct expansion meanings", "ambiguous"),
            AnalysisQuery::resolve("singular selection keeps first expanded use", "ambiguous"),
        ],
        expect![[r#"
            local user @ 16:13-16:17 // local through nested expansion
            fn id @ 4:12-4:14 // method through nested expansion
            field id @ 1:23-1:25 // field through nested expansion
            fn make_user @ 6:8-6:17 // function through nested expansion
            module crate @ <root> // path qualifier
            fn make_user @ 6:8-6:17 // qualified function
            field id @ 1:23-1:25 // record field
            fn id @ 4:12-4:14 // member assembled by template
            fn id @ 4:12-4:14 // repeated expression
            macro inner @ 8:14-8:19 // nested invocation name
            struct User @ 1:12-1:16 // nested type argument
            local captured @ 27:15-27:23 // pattern binding
            local captured @ 27:15-27:23 // use of pattern binding

            // distinct expansion meanings
            fn run @ 33:21-33:24
            fn run @ 34:22-34:25

            fn run @ 33:21-33:24 // singular selection keeps first expanded use
        "#]],
    );
}

#[test]
fn macro_argument_goto_type_keeps_all_expanded_return_types() {
    check_analysis_queries(
        r#"
//- /src/lib.rs crate:macro_navigation_types
pub struct A;
pub struct B;
pub struct First;
pub struct Second;
impl First { pub fn run(&self) -> A { A } }
impl Second { pub fn run(&self) -> B { B } }
macro_rules! both { ($method:ident) => { (First.$method(), Second.$method()) }; }
macro_rules! duplicate { ($value:expr) => { ($value, $value) }; }
pub fn demo() {
    let _ = both!($direct$run);
    let _ = duplicate!(both!($nested$run));
}
"#,
        &[
            AnalysisQuery::goto_type("distinct return types", "direct"),
            AnalysisQuery::goto_type("nested repeated return types", "nested"),
        ],
        expect![[r#"
            // distinct return types
            struct A @ 1:12-1:13
            struct B @ 2:12-2:13

            // nested repeated return types
            struct A @ 1:12-1:13
            struct B @ 2:12-2:13
        "#]],
    );
}

#[test]
fn references_keep_both_meanings_of_a_copied_macro_name() {
    check_analysis_queries(
        FIXTURE,
        &[
            AnalysisQuery::references("first method", "first", ReferenceQuery::all()),
            AnalysisQuery::references("second method", "second", ReferenceQuery::all()),
        ],
        expect![[r#"
            // first method
            `run` @ src/lib.rs:33:21-33:24
            `run` @ src/lib.rs:36:44-36:47

            // second method
            `run` @ src/lib.rs:34:22-34:25
            `run` @ src/lib.rs:36:44-36:47
        "#]],
    );
}

#[test]
fn generated_sibling_bodies_keep_each_meaning_of_a_copied_name() {
    check_analysis_queries(
        r#"
//- /macros/src/lib.rs crate:generated_definitions root:macros
pub struct Left;
pub struct Right;
impl Left { pub fn $left$run(&self) -> u8 { 1 } }
impl Right { pub fn $right$run(&self) -> bool { true } }

#[macro_export]
macro_rules! forward { ($value:expr) => { $value }; }
#[macro_export]
macro_rules! emit {
    ($member:ident) => {
        fn first() { $crate::forward!($crate::Left.$member()); }
        fn second() { $crate::Right.$member(); }
    };
}

//- /app/src/lib.rs crate:generated_consumer root:app deps:generated_definitions
generated_definitions::emit!(r$module$un);
pub fn nested() { generated_definitions::emit!(r$local$un); }
struct Host;
impl Host { generated_definitions::emit!(r$member$un); }
"#,
        &[
            AnalysisQuery::hover("module expansion", "module").in_lib("generated_consumer"),
            AnalysisQuery::goto("module expansion", "module").in_lib("generated_consumer"),
            AnalysisQuery::hover("body-local expansion", "local").in_lib("generated_consumer"),
            AnalysisQuery::goto("body-local expansion", "local").in_lib("generated_consumer"),
            AnalysisQuery::goto("member expansion", "member").in_lib("generated_consumer"),
            AnalysisQuery::references(
                "references in generated bodies",
                "left",
                ReferenceQuery::all(),
            )
            .in_lib("generated_definitions"),
            AnalysisQuery::references(
                "right references in generated bodies",
                "right",
                ReferenceQuery::all(),
            )
            .in_lib("generated_definitions"),
        ],
        expect![[r#"
            // module expansion
            range: 1:30-1:33
            block:
              kind: method
              path: generated_definitions::Left::run
              signature:
                pub fn run(&self) -> u8
            block:
              kind: method
              path: generated_definitions::Right::run
              signature:
                pub fn run(&self) -> bool

            // module expansion
            fn run @ 3:20-3:23
            fn run @ 4:21-4:24

            // body-local expansion
            range: 2:48-2:51
            block:
              kind: method
              path: generated_definitions::Left::run
              signature:
                pub fn run(&self) -> u8
            block:
              kind: method
              path: generated_definitions::Right::run
              signature:
                pub fn run(&self) -> bool

            // body-local expansion
            fn run @ 3:20-3:23
            fn run @ 4:21-4:24

            // member expansion
            fn run @ 3:20-3:23
            fn run @ 4:21-4:24

            // references in generated bodies
            `run` @ generated_consumer/src/lib.rs:1:30-1:33
            `run` @ generated_consumer/src/lib.rs:2:48-2:51
            `run` @ generated_consumer/src/lib.rs:4:42-4:45
            `run` @ generated_definitions/src/lib.rs:3:20-3:23

            // right references in generated bodies
            `run` @ generated_consumer/src/lib.rs:1:30-1:33
            `run` @ generated_consumer/src/lib.rs:2:48-2:51
            `run` @ generated_consumer/src/lib.rs:4:42-4:45
            `run` @ generated_definitions/src/lib.rs:4:21-4:24
        "#]],
    );
}

#[test]
fn forwarded_dollar_crate_in_generated_bodies_keeps_its_defining_crate() {
    check_analysis_queries(
        r#"
//- /macros/src/lib.rs crate:forwarding_defs root:macros
pub fn value() -> u8 { 1 }
#[macro_export]
macro_rules! emit {
    ($name:ident) => { fn first() { forward_expr!($crate::$name()); } };
}
#[macro_export]
macro_rules! forward {
    ($name:ident) => { forward_item!($crate::$name()); };
}

//- /app/src/lib.rs crate:forwarding_app root:app deps:forwarding_defs
macro_rules! forward_expr { ($value:expr) => { $value }; }
macro_rules! forward_item { ($value:expr) => { fn second() { $value; } }; }
fn value() -> bool { true }
forwarding_defs::emit!(va$expression$lue);
forwarding_defs::forward!(va$item$lue);
"#,
        &[
            AnalysisQuery::hover("forwarded expression", "expression").in_lib("forwarding_app"),
            AnalysisQuery::hover("forwarded item", "item").in_lib("forwarding_app"),
        ],
        expect![[r#"
            // forwarded expression
            range: 4:24-4:29
            block:
              kind: fn
              path: forwarding_defs::value
              signature:
                pub fn value() -> u8

            // forwarded item
            range: 5:27-5:32
            block:
              kind: fn
              path: forwarding_defs::value
              signature:
                pub fn value() -> u8
        "#]],
    );
}

#[test]
fn dollar_crate_in_generated_types_keeps_its_defining_crate() {
    check_analysis_queries(
        r#"
//- /macros/src/lib.rs crate:widget_macros root:macros
pub struct Widget<T>(pub T);
impl<T> Widget<T> {
    pub fn new() -> Self { loop {} }
}
#[macro_export]
macro_rules! make {
    () => { fn direct() -> $crate::Widget<u8> { loop {} } };
}
#[macro_export]
macro_rules! forward {
    () => { emit_type!($crate::Widget<u8>); };
}
#[macro_export]
macro_rules! widget_type { () => { $crate::Widget<u8> }; }
#[macro_export]
macro_rules! construct { () => { $crate::Widget::<u8>::new() }; }

//- /app/src/lib.rs crate:widget_app root:app deps:widget_macros
struct Widget;
macro_rules! emit_type {
    ($ty:ty) => { fn forwarded() -> $ty { loop {} } };
}
widget_macros::make!();
widget_macros::forward!();
fn observe() {
    let di$direct$rect_result = direct();
    let fo$forwarded$rwarded_result = forwarded();
    let an$annotation$notated: widget_macros::widget_type!() = loop {};
    let fr$associated$om_method = widget_macros::construct!();
}
"#,
        &[
            AnalysisQuery::ty("generated signature", "direct").in_lib("widget_app"),
            AnalysisQuery::ty("forwarded signature", "forwarded").in_lib("widget_app"),
            AnalysisQuery::ty("expanded annotation", "annotation").in_lib("widget_app"),
            AnalysisQuery::ty("associated call", "associated").in_lib("widget_app"),
        ],
        expect![[r#"
            nominal struct widget_macros[lib]::crate::Widget<u8> // generated signature
            nominal struct widget_macros[lib]::crate::Widget<u8> // forwarded signature
            nominal struct widget_macros[lib]::crate::Widget<u8> // expanded annotation
            nominal struct widget_macros[lib]::crate::Widget<u8> // associated call
        "#]],
    );
}

#[test]
fn selected_cfg_arm_bodies_use_the_written_token_ranges() {
    check_analysis_queries_with_fake_sysroot(
        r#"
//- /src/lib.rs crate:cfg_arm_body
pub fn calculate() -> u8 { 1 }
cfg_select! {
    true => {
        cfg_select! {
            true => {
                pub fn selected() -> u8 { cal$call$culate() }
            }
        }
    }
}
"#,
        &[
            AnalysisQuery::hover("call in selected arm", "call").in_lib("cfg_arm_body"),
            AnalysisQuery::goto("call in selected arm", "call").in_lib("cfg_arm_body"),
        ],
        expect![[r#"
            // call in selected arm
            range: 6:43-6:52
            block:
              kind: fn
              path: cfg_arm_body::calculate
              signature:
                pub fn calculate() -> u8

            fn calculate @ 1:8-1:17 // call in selected arm
        "#]],
    );
}

#[test]
fn macro_arguments_keep_external_crate_provenance() {
    check_analysis_queries(
        r#"
//- /macros/src/lib.rs crate:forwarding_macros root:macros
#[macro_export]
macro_rules! inner { ($value:expr) => { $value }; }
#[macro_export]
macro_rules! forward { ($($value:tt)*) => { $crate::inner!($($value)*) }; }

//- /app/src/lib.rs crate:macro_consumer root:app deps:forwarding_macros
pub struct User { pub r#type: u32 }
impl User { pub fn id(&self) -> u32 { self.r#type } }
pub fn demo(user: User) {
    let _ = forwarding_macros::forward!($receiver$user.$method$id());
    let _ = forwarding_macros::forward!(user.$field$r#type);
}
"#,
        &[
            AnalysisQuery::hover("external macro receiver", "receiver").in_lib("macro_consumer"),
            AnalysisQuery::goto("external macro receiver", "receiver").in_lib("macro_consumer"),
            AnalysisQuery::hover("external macro method", "method").in_lib("macro_consumer"),
            AnalysisQuery::goto("external macro method", "method").in_lib("macro_consumer"),
            AnalysisQuery::hover("raw field argument", "field").in_lib("macro_consumer"),
            AnalysisQuery::goto("raw field argument", "field").in_lib("macro_consumer"),
        ],
        expect![[r#"
            // external macro receiver
            range: 4:41-4:45
            block:
              kind: variable
              signature:
                let user: User

            local user @ 3:13-3:17 // external macro receiver

            // external macro method
            range: 4:46-4:48
            block:
              kind: method
              path: macro_consumer::User::id
              signature:
                pub fn id(&self) -> u32

            fn id @ 2:20-2:22 // external macro method

            // raw field argument
            range: 5:46-5:52
            block:
              kind: field
              path: macro_consumer::User
              signature:
                pub r#type: u32

            field r#type @ 1:23-1:29 // raw field argument
        "#]],
    );
}

#[test]
fn builtin_macro_arguments_keep_expression_meanings() {
    check_analysis_queries_with_fake_sysroot(
        r#"
//- /src/lib.rs crate:builtin_navigation
use std::format_args as arguments;
pub struct User { pub id: u32 }
pub struct Profile;
impl User {
    pub fn profile(&self) -> Profile { Profile }
    pub fn valid(&self) -> bool { true }
}
pub fn identity<T, U>(value: T) -> T { value }
macro_rules! forward { ($($value:tt)*) => { $($value)* }; }
pub fn demo(user: User) {
    let _ = format!("{}", $receiver$user.id);
    let _ = format!("{}", user.$field$id);
    let _ = format!("{named}", named = user.$named$id);
    assert!(user.$condition$valid(), "{}", user.$message$id);
    let _ = forward!(format!("{}", forward!(user.$nested$id)));
    let _ = format!("{:?}", user.$method$profile());
    let _ = format_args_nl!("{}", user.$newline$id);
    let _ = arguments!("{}", $alias$user.id);
    let _ = format!("{:?}", (|left: User, right: User| left.$closure$id)(user, user));
    let _ = format!("{}", identity::<User, Profile>(user).$generic$id);
}
"#,
        &[
            AnalysisQuery::hover("format receiver", "receiver").in_lib("builtin_navigation"),
            AnalysisQuery::goto("format receiver", "receiver").in_lib("builtin_navigation"),
            AnalysisQuery::hover("format field", "field").in_lib("builtin_navigation"),
            AnalysisQuery::goto("format field", "field").in_lib("builtin_navigation"),
            AnalysisQuery::goto("named format value", "named").in_lib("builtin_navigation"),
            AnalysisQuery::hover("assert condition", "condition").in_lib("builtin_navigation"),
            AnalysisQuery::goto("assert condition", "condition").in_lib("builtin_navigation"),
            AnalysisQuery::goto("assert message value", "message").in_lib("builtin_navigation"),
            AnalysisQuery::goto("nested macro value", "nested").in_lib("builtin_navigation"),
            AnalysisQuery::hover("format method", "method").in_lib("builtin_navigation"),
            AnalysisQuery::goto("format method", "method").in_lib("builtin_navigation"),
            AnalysisQuery::goto_type("format method return type", "method")
                .in_lib("builtin_navigation"),
            AnalysisQuery::goto("newline format value", "newline").in_lib("builtin_navigation"),
            AnalysisQuery::goto("aliased builtin value", "alias").in_lib("builtin_navigation"),
            AnalysisQuery::goto("closure with comma-separated parameters", "closure")
                .in_lib("builtin_navigation"),
            AnalysisQuery::goto("call with comma-separated type arguments", "generic")
                .in_lib("builtin_navigation"),
        ],
        expect![[r#"
            // format receiver
            range: 11:27-11:31
            block:
              kind: variable
              signature:
                let user: User

            local user @ 10:13-10:17 // format receiver

            // format field
            range: 12:32-12:34
            block:
              kind: field
              path: builtin_navigation::User
              signature:
                pub id: u32

            field id @ 2:23-2:25 // format field
            field id @ 2:23-2:25 // named format value

            // assert condition
            range: 14:18-14:23
            block:
              kind: method
              path: builtin_navigation::User::valid
              signature:
                pub fn valid(&self) -> bool

            fn valid @ 6:12-6:17 // assert condition
            field id @ 2:23-2:25 // assert message value
            field id @ 2:23-2:25 // nested macro value

            // format method
            range: 16:34-16:41
            block:
              kind: method
              path: builtin_navigation::User::profile
              signature:
                pub fn profile(&self) -> Profile

            fn profile @ 5:12-5:19 // format method
            struct Profile @ 3:12-3:19 // format method return type
            field id @ 2:23-2:25 // newline format value
            local user @ 10:13-10:17 // aliased builtin value
            field id @ 2:23-2:25 // closure with comma-separated parameters
            field id @ 2:23-2:25 // call with comma-separated type arguments
        "#]],
    );
}

#[test]
fn builtin_assert_constrains_its_condition_and_preserves_shadowing() {
    check_analysis_with_fake_sysroot(
        r#"
//- /src/lib.rs crate:builtin_inference
pub fn make<T>() -> T { loop {} }
pub struct User;
pub fn demo() {
    let value = make();
    let assertion$0 = assert!(val$1ue); // ty("assert result").in_lib("builtin_inference"), ty("assert condition expectation").in_lib("builtin_inference")
    let arguments$0 = format_args!("{}", value); // ty("format result").in_lib("builtin_inference")
}
pub mod custom {
    macro_rules! assert { ($value:expr) => { $value }; }
    pub fn demo(user: super::User) {
        let value$0 = assert!(user); // ty("user-defined assert result").in_lib("builtin_inference")
    }
}
"#,
        expect![[r#"
            () // assert result
            bool // assert condition expectation
            nominal struct core[lib]::crate::fmt::Arguments // format result
            nominal struct builtin_inference[lib]::crate::User // user-defined assert result
        "#]],
    );
}

#[test]
fn format_captures_use_lexical_scope_and_literal_source_ranges() {
    check_analysis_queries_with_fake_sysroot(
        r###"
//- /src/lib.rs crate:format_captures
use std::format_args as arguments;
pub struct User;
impl User {
    pub fn show(&self) { let _ = format!("{$self_capture$self:?}"); }
}
macro_rules! forward { ($value:expr) => { $value }; }
pub fn demo(user: User, café: u32, number: f64, width: usize, precision: usize, r#type: u8) {
    let _ = format_args!("hello {$local$user:?}");
    let _ = arguments!(r##"{{escaped}} {$raw$user:?}"##);
    let _ = format_args!("\t☕ {$unicode$caf\u{e9}}");
    let _ = format_args!("\u{7b}$escaped_braces$user\u{7d}");
    let _ = format_args!("continued\
        {$continued$user  }");
    let _ = format_args!("{number:>$width$width$.$precision$precision$}");
    let _ = format!("{label} {$named_sibling$user:?}", label = 42);
    let _ = format!("{$keyword$type}");
    assert!(true, "bad {$assert_capture$user:?}");
    let _ = forward!(format!("{$nested$user:?}"));
    let _ = format_args_nl!("{$newline$user:?}");
    {
        let user = 10u64;
        let _ = format!("{$shadow$user}");
    }
}
"###,
        &[
            AnalysisQuery::hover("implicit local", "local").in_lib("format_captures"),
            AnalysisQuery::goto("implicit local", "local").in_lib("format_captures"),
            AnalysisQuery::goto_type("implicit local type", "local").in_lib("format_captures"),
            AnalysisQuery::goto("raw string and escaped braces", "raw").in_lib("format_captures"),
            AnalysisQuery::hover("escaped Unicode identifier", "unicode").in_lib("format_captures"),
            AnalysisQuery::goto("escaped Unicode identifier", "unicode").in_lib("format_captures"),
            AnalysisQuery::goto("escaped opening and closing braces", "escaped_braces")
                .in_lib("format_captures"),
            AnalysisQuery::hover("line continuation and trailing whitespace", "continued")
                .in_lib("format_captures"),
            AnalysisQuery::hover("width capture", "width").in_lib("format_captures"),
            AnalysisQuery::goto("width capture", "width").in_lib("format_captures"),
            AnalysisQuery::goto("precision capture", "precision").in_lib("format_captures"),
            AnalysisQuery::goto("capture beside explicit named argument", "named_sibling")
                .in_lib("format_captures"),
            AnalysisQuery::goto("raw identifier binding", "keyword").in_lib("format_captures"),
            AnalysisQuery::goto("assert message capture", "assert_capture")
                .in_lib("format_captures"),
            AnalysisQuery::goto("nested macro capture", "nested").in_lib("format_captures"),
            AnalysisQuery::goto("newline formatting capture", "newline").in_lib("format_captures"),
            AnalysisQuery::hover("shadowed local capture", "shadow").in_lib("format_captures"),
            AnalysisQuery::goto("shadowed local capture", "shadow").in_lib("format_captures"),
            AnalysisQuery::hover("self capture", "self_capture").in_lib("format_captures"),
        ],
        expect![[r#"
            // implicit local
            range: 8:34-8:38
            block:
              kind: variable
              signature:
                let user: User

            local user @ 7:13-7:17 // implicit local
            struct User @ 2:12-2:16 // implicit local type
            local user @ 7:13-7:17 // raw string and escaped braces

            // escaped Unicode identifier
            range: 10:34-10:43
            block:
              kind: variable
              signature:
                let café: u32

            local café @ 7:25-7:30 // escaped Unicode identifier
            local user @ 7:13-7:17 // escaped opening and closing braces

            // line continuation and trailing whitespace
            range: 13:10-13:14
            block:
              kind: variable
              signature:
                let user: User

            // width capture
            range: 14:36-14:41
            block:
              kind: variable
              signature:
                let width: usize

            local width @ 7:50-7:55 // width capture
            local precision @ 7:64-7:73 // precision capture
            local user @ 7:13-7:17 // capture beside explicit named argument
            local r#type @ 7:82-7:88 // raw identifier binding
            local user @ 7:13-7:17 // assert message capture
            local user @ 7:13-7:17 // nested macro capture
            local user @ 7:13-7:17 // newline formatting capture

            // shadowed local capture
            range: 22:27-22:31
            block:
              kind: variable
              signature:
                let user: u64

            local user @ 21:13-21:17 // shadowed local capture

            // self capture
            range: 4:44-4:48
            block:
              kind: variable
              signature:
                let self: &User
        "#]],
    );
}

#[test]
fn copied_member_names_and_single_segment_pattern_paths_are_occurrences() {
    check_analysis_queries(
        r#"
//- /src/lib.rs crate:copied_names
enum Choice { Chosen(u8) }
use Choice::Chosen;
macro_rules! declare {
    ($field:ident, $variant:ident) => {
        struct Hidden { $field: u8 }
        enum Local { $variant }
    };
}
macro_rules! read {
    ($variant:ident) => { match Chosen(1) { $variant(value) => value } };
}
pub fn demo() {
    declare!(co$field$pied, Na$variant$med);
    let _ = Hidden { copied: 0 };
    let _ = Local::Named;
    let _ = read!(Cho$pattern$sen);
}
"#,
        &[
            AnalysisQuery::references("copied field declaration", "field", ReferenceQuery::all()),
            AnalysisQuery::references(
                "copied variant declaration",
                "variant",
                ReferenceQuery::all(),
            ),
            AnalysisQuery::goto("copied pattern constructor", "pattern"),
            AnalysisQuery::references(
                "copied pattern constructor",
                "pattern",
                ReferenceQuery::all(),
            ),
        ],
        expect![[r#"
            // copied field declaration
            `copied` @ src/lib.rs:13:14-13:20
            `copied` @ src/lib.rs:14:22-14:28

            // copied variant declaration
            `Named` @ src/lib.rs:13:22-13:27
            `Named` @ src/lib.rs:15:20-15:25

            variant Chosen @ 1:15-1:21 // copied pattern constructor

            // copied pattern constructor
            `Chosen` @ src/lib.rs:1:15-1:21
            `Chosen` @ src/lib.rs:2:13-2:19
            `Chosen` @ src/lib.rs:16:19-16:25
        "#]],
    );
}

#[test]
fn rename_preserves_the_format_capture_spelling_of_keywords() {
    check_analysis_queries_with_fake_sysroot(
        r#"
//- /src/lib.rs crate:format_rename
pub fn demo(va$rename$lue: u8) {
    let _ = format_args!("{value}");
}
"#,
        &[AnalysisQuery::rename("rename as keyword", "rename", "type").in_lib("format_rename")],
        expect![[r#"
            // rename as keyword
            target `value` @ format_rename/src/lib.rs:1:13-1:18
            `value` -> `r#type` @ format_rename/src/lib.rs:1:13-1:18
            `value` -> `type` @ format_rename/src/lib.rs:2:28-2:33
        "#]],
    );
}

#[test]
fn format_captures_keep_each_nested_expansion_meaning() {
    check_analysis_queries_with_fake_sysroot(
        r#"
//- /macros/src/lib.rs crate:capture_macros root:macros
#[macro_export]
macro_rules! inner {
    ($name:ident, $template:literal) => {{
        let $name = $crate::First;
        let first = format_args!($template);
        let $name = $crate::Second;
        let second = format_args!($template);
        (first, second)
    }};
}
#[macro_export]
macro_rules! outer { ($($input:tt)*) => { $crate::inner!($($input)*) }; }
pub struct First;
pub struct Second;

//- /app/src/lib.rs crate:capture_consumer root:app deps:capture_macros
pub fn demo() {
    let _ = capture_macros::outer!(value, "{$capture$value:?}");
}
"#,
        &[
            AnalysisQuery::hover("distinct capture meanings", "capture").in_lib("capture_consumer"),
            AnalysisQuery::goto("capture binding", "capture").in_lib("capture_consumer"),
            AnalysisQuery::goto_type("distinct capture types", "capture")
                .in_lib("capture_consumer"),
        ],
        expect![[r#"
            // distinct capture meanings
            range: 2:45-2:50
            block:
              kind: variable
              signature:
                let value: First
            block:
              kind: variable
              signature:
                let value: Second

            local value @ 2:36-2:41 // capture binding

            // distinct capture types
            struct First @ 13:12-13:17
            struct Second @ 14:12-14:18
        "#]],
    );
}
