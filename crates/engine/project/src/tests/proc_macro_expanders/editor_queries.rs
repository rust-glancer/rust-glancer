use std::fs;

use rg_analysis::{CompletionQuery, CompletionResult, HoverInfo, NavigationTarget, ReferenceQuery};
use rg_ir_model::Span;
use rg_profile::test_support::ProfileTest;
use rg_source::CapturedSource;
use rg_std::CancellationToken;
use test_fixture::{fixture_crate_with_markers, testonly::MarkedText};

use super::{attribute_fixture_spec, function_fixture_spec, utils::project_with_bundled_expander};
use crate::{
    FileContext, ProjectSnapshot, SavedFileChange, profile_descriptors,
    testonly::{ProjectFixture, ProjectSourceFixture},
};

/// Exercise expander support through the same Project queries the editor uses.
/// The fixture is a Cargo workspace with a proc-macro crate and a local bundle.
/// Cargo resolves the dependency under the name `provider`, while the bundle
/// belongs to `macro-provider`, the package that actually defines the exports.
///
/// The `$marker$` positions in the fixture are the places an editor request would
/// start. Some are uses of generated items, such as the constructor from a
/// re-exported derive. Others are inputs to an expander, such as a parameter in
/// `skip(...)`, a path in a string, or an option with a hover note.
///
/// The checks share one indexed workspace. They show which names become
/// visible, which written scopes resolve inputs, and when the editor has
/// enough information to rename a name it can navigate to.
#[test]
fn resolved_expanders_contribute_declarations_and_consumed_references() {
    let fixture = ProjectFixture::build(include_str!("editor_queries.fixture"));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };

        // The provider's test target and a consumer of its re-export can use the same derive.
        editor.check_definitions(&[
            ("provider_constructor", Some("new")),
            ("constructor", Some("new")),
        ]);
        let targets = editor.definitions_at("nested_ctor");
        let [constructor] = targets.as_slice() else {
            panic!("expected one constructor from the derive inside a replacement: {targets:?}");
        };
        assert_eq!(constructor.name, "new");
        assert!(
            constructor.span.is_some(),
            "a derive introduced by a template navigates to its written invocation"
        );

        // A replacement changes the visible items. Invalid output in member position
        // leaves the written method available. A bang expander can also add a member.
        editor.check_definitions(&[
            ("getter", Some("getter")),
            ("removed_field", None),
            ("method_new", Some("rewritten")),
            ("method_old", None),
            ("method_kept", Some("kept_method")),
            ("method_generated", Some("generated_method")),
        ]);

        // The later textual macro wins. The source-file restriction applies to
        // both a direct replacement and an include reached through its output.
        editor.check_definitions(&[
            ("later_macro_output", Some("Later")),
            ("earlier_macro_output", None),
            ("kept_item", Some("Kept")),
            ("forbidden_include", None),
        ]);

        // Attribute reads use the written parameter scope, even for an attribute
        // imported inside a block. The function body has its own locals.
        editor.check_definitions(&[
            ("callback_type", Some("Policy")),
            ("callback", Some("choose")),
            ("local_arg", Some("request")),
            ("local_field", Some("nested")),
            ("expr_param", Some("request")),
            ("expr_field", Some("nested")),
            ("expr_method", Some("number")),
            ("written_param", Some("request")),
            ("later_in_attr", None),
            ("method_read", Some("argument")),
            ("parameter_read", Some("request")),
        ]);

        // The derive reads the with path. The identically spelled wire name is
        // an ordinary string. Bang rules can describe type and expression inputs.
        editor.check_definitions(&[
            ("module_read", Some("codec")),
            ("wire_name", None),
            ("encode_read", Some("encode")),
            ("bound", Some("request")),
            ("stmt_read", Some("request")),
            ("row", Some("Packet")),
        ]);

        editor.check_notes();
        editor.check_rename_and_references();

        let (_, completion) = editor.completions_at("bare_dot");
        assert!(
            completion.items.iter().any(|item| item.label == "getter"),
            "complete the receiver inside the bind expression: {completion:?}"
        );
    });
}

#[test]
fn reexported_macros_use_each_callers_dependency_names() {
    let fixture = ProjectFixture::build(include_str!("dependency_paths.fixture"));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        // The derive checks for a literal Rust name. The function-like
        // macro follows a package even when the caller renamed it.
        editor.check_definitions(&[
            ("direct", Some("direct")),
            ("facade", Some("via_facade")),
            ("renamed", Some("direct")),
            ("fallback", Some("via_facade")),
        ]);
    });
}

#[test]
fn hover_tracks_the_abi_selected_by_the_function_body() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr() (pub fn $name:ident(value: u32) -> u32 { 0 }) => {
        pub extern "C" fn $name(value: u32) -> u32 { 0 }
    };
    attr() (pub fn $name:ident(value: u32) -> u32 $body:block) => {
        pub extern "system" fn $name(value: u32) -> u32 { value }
    };
}
"#,
        r#"
fn use_callback() {
    let _ = $callback$callback;
}

#[provider::observe]
pub fn callback(value: u32) -> u32 { value }
"#,
    ));

    let check = |snapshot: ProjectSnapshot<'_>, signature: &str| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_hover_signatures(&[("callback", signature)]);
    };
    let system = r#"pub extern "system" fn callback(value: u32) -> u32"#;
    fixture
        .project()
        .inspect(|snapshot| check(snapshot, system));

    let path = fixture.path("src/lib.rs");
    let text = fs::read_to_string(&path).unwrap();
    let edit = |body: &str, signature: &str| {
        let source = CapturedSource::new(&path, text.replace("{ value }", body)).unwrap();
        fixture
            .project()
            .with_editor_snapshot(&[source], CancellationToken::new(), |snapshot| {
                check(snapshot, signature);
                Ok(())
            })
            .unwrap();
    };

    // The rule discards this body, even though the written item grows.
    let profile = ProfileTest::start(profile_descriptors(), "def_map.construction");
    edit("{ value + 1 }", system);
    assert_eq!(
        profile
            .finish()
            .inner()
            .counter("def_map.construction.import_resolution.runs")
            .unwrap_or_default(),
        0
    );

    // The header is still unchanged, but this body selects a different rule.
    edit("{ 0 }", r#"pub extern "C" fn callback(value: u32) -> u32"#);
}

#[test]
fn macro_reexport_from_an_rlib_dependency_supplies_generated_items() {
    let fixture = ProjectFixture::build(
        r#"
//- /Cargo.toml
[package]
name = "consumer"
version = "0.1.0"
edition = "2024"
[dependencies]
facade = { path = "facade" }
[workspace]
exclude = ["facade", "provider"]
//- /facade/Cargo.toml
[package]
name = "facade"
version = "1.0.0"
edition = "2024"
[lib]
crate-type = ["rlib"]
[dependencies]
provider = { path = "../provider" }
//- /facade/src/lib.rs
pub use provider::generate;
//- /provider/Cargo.toml
[package]
name = "provider"
version = "1.0.0"
edition = "2024"
[lib]
proc-macro = true
//- /provider/src/lib.rs
extern crate proc_macro;

#[proc_macro]
pub fn generate(_: proc_macro::TokenStream) -> proc_macro::TokenStream {
    proc_macro::TokenStream::new()
}
//- /.rust-glancer/config.toml
[proc-macros]
bundles = ["expanders"]
//- /expanders/bundle.toml
format = 1
edition = "2024"
[applies]
package = "provider"
source = "path:provider"
version = "1.0.0"
[[macros]]
kind = "function"
export = "generate"
rules = "generate.rge"
//- /expanders/generate.rge
macro_rules! generate {
    ($name:ident) => { pub fn $name() -> u16 { 42 } };
}
//- /src/lib.rs
facade::generate!($macro_input$accessor);

fn call() {
    let _ = $call$accessor();
}
"#,
    );

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_hover_signatures(&[("call", "pub fn accessor() -> u16")]);

        let (context, offset) = editor.position("macro_input");
        let targets = editor.definitions_at("call");
        let [target] = targets.as_slice() else {
            panic!("expected one definition for the generated function: {targets:?}");
        };
        assert_eq!(target.file_id, context.file);
        assert_eq!(target.span.expect("macro input range").start, offset);
    });
}

#[test]
fn opaque_expander_results_supply_types_and_keep_input_reads() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        r#"
macro_rules! observe {
    (read $value:ident) => opaque(Payload)
        reads { expr($value); note($value, option); };
    (type $ty:ty) => opaque($ty);
    (infer) => opaque(_);
    (stop) => opaque(!);
    (rust) => { opaque() };
}
"#,
        r#"
use provider::observe;

struct Payload;
fn opaque() -> bool { true }

fn example() {
    let input = 42u16;
    let $known$known = observe!(read $read$input);
    let $copied$copied = observe!(type crate::$type_input$Payload);
    let $inferred$inferred = observe!(infer);
    let _: u16 = inferred;
    let $unconstrained$unconstrained = observe!(infer);
    let $stopped$stopped = { observe!(stop); 42u16 };
    let $ordinary$ordinary = observe!(rust);
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_hover_signatures(&[
            ("known", "let known: Payload"),
            ("copied", "let copied: Payload"),
            ("inferred", "let inferred: u16"),
            ("unconstrained", "let unconstrained: _"),
            ("stopped", "let stopped: !"),
            ("ordinary", "let ordinary: bool"),
        ]);
        editor.check_definitions(&[("read", Some("input")), ("type_input", Some("Payload"))]);
        let hover = editor.hover_at("read").expect("the input has a hover");
        assert!(
            hover.blocks.iter().any(|block| {
                block
                    .docs
                    .as_deref()
                    .is_some_and(|docs| docs.contains("First description."))
            }),
            "{hover:?}"
        );
    });
}

#[test]
fn copied_body_in_a_rewritten_function_keeps_navigation_and_completion() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr() (fn $name:ident() -> u16 $body:block) => {
        fn $name() -> Option<u16> {
            Some(unsafe $body)
        }
    };
    attr(helper) (fn $name:ident() -> u16 $body:block) => {
        fn $name() -> Option<u16> {
            Some(evaluate!($body))
        }
    };
}
"#,
        r#"
macro_rules! pass { ($value:expr) => { $value }; }
macro_rules! pass_pat { ($pat:pat) => { $pat }; }
macro_rules! pass_type { ($ty:ty) => { $ty }; }
macro_rules! evaluate { ($body:block) => { (|| $body)() }; }

struct $payload_decl$Payload { size: u16 }
impl Payload {
    fn $method_decl$measure(self) -> u16 { self.size }
}

#[provider::observe]
fn run() -> u16 {
    let payload: Payload$annotation$ = Payload { si$field$: 3 };
    $blank_line$
    let $binding$value = payload$local$.$method$measure$member$();
    let pass_pat!($pattern_binding$other): pass_type!($type_use$Payload) = Payload { size: 4 };
    pass!($statement_use$value);
    let _ = Payload::measure$associated$($pattern_use$other);
    $direct_use$value + pass!($nested_use$value)
}

#[provider::observe(helper)]
fn run_with_helper() -> u16 {
    let $helper_binding$forwarded = 5u16;
    $helper_use$forwarded
}

fn call() {
    let _ = $rewritten$run();
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_hover_signatures(&[
            ("rewritten", "fn run() -> Option<u16>"),
            ("method", "fn measure(self) -> u16"),
        ]);
        editor.check_completions(&[
            ("member", "measure", Some("measure")),
            ("associated", "measure", Some("measure")),
            ("local", "payload", Some("payload")),
            ("field", "size", Some("si")),
            ("annotation", "Payload", Some("Payload")),
            ("blank_line", "payload", Some("")),
            ("blank_line", "value", None),
        ]);
        for (marker, declaration, name) in [
            ("direct_use", "binding", "value"),
            ("nested_use", "binding", "value"),
            ("statement_use", "binding", "value"),
            ("type_use", "payload_decl", "Payload"),
            ("pattern_use", "pattern_binding", "other"),
            ("helper_use", "helper_binding", "forwarded"),
        ] {
            let (context, offset) = editor.position(declaration);
            let targets = editor.definitions_at(marker);
            let [target] = targets.as_slice() else {
                panic!("expected one definition at {marker}: {targets:?}");
            };
            assert_eq!(target.name, name, "{marker}");
            assert_eq!(target.file_id, context.file, "{marker}");
            assert_eq!(target.span.unwrap().start, offset, "{marker}");
        }

        let (context, declaration) = editor.position("method_decl");
        let (_, call) = editor.position("method");
        let references = snapshot
            .analysis()
            .references(
                context.crate_ref,
                context.file,
                declaration,
                ReferenceQuery::find_references(&[context.crate_ref], false),
            )
            .unwrap();
        assert!(
            references
                .iter()
                .any(|reference| reference.file_id == context.file && reference.span.start == call),
            "the reference search from the method declaration finds the copied call"
        );
    });
}

#[test]
fn rename_only_updates_generated_names_with_a_fixed_affix() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr() ($d:named_struct) => keep {
        ${let builder = { ${concat(${d.name}, Builder)} } {
            struct $builder;
            struct ${concat($builder, Error)};
        }}
        struct ${concat(${d.name}, _, ${snake_case(d.name)})};
    };
}
"#,
        r#"
#[provider::observe]
struct $decl$Order {}
fn use_types(_: $simple$OrderBuilder, _: $nested$OrderBuilderError, _: $combined$Order_order) {}
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_definitions(&[("combined", Some("Order_order"))]);
        let (context, declaration) = editor.position("decl");
        let result = snapshot
            .analysis()
            .rename(
                context.crate_ref,
                context.file,
                declaration,
                "Purchase",
                ReferenceQuery::find_references(&[context.crate_ref], true),
            )
            .unwrap()
            .expect("the written name can be renamed");
        let edits = result
            .edits
            .iter()
            .map(|edit| (edit.span.start, edit.new_text.as_str()))
            .collect::<Vec<_>>();
        assert!(edits.contains(&(declaration, "Purchase")));
        assert!(edits.contains(&(editor.position("simple").1, "PurchaseBuilder")));
        assert!(edits.contains(&(editor.position("nested").1, "PurchaseBuilderError")));
        // Replacing only the prefix would produce `Purchase_order`.
        assert!(
            !edits
                .iter()
                .any(|(offset, _)| *offset == editor.position("combined").1)
        );
    });
}

#[test]
fn copied_field_tokens_resolve_to_generated_signatures() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr() ($s:named_struct) => {
        struct ${s.name};
        impl ${s.name} {
            ${for f in s.fields {
                fn ${f.name}(&self) -> ${f.ty} { unimplemented!() }
                fn ${concat(set_, ${f.name})}(&mut self, value: ${f.ty}) {}
            }}
        }
    };
}
"#,
        r#"
struct Payload;

#[provider::observe]
struct Handle {
    #[doc = "$unmapped$An input field."]
    $field_name$value: $field_type$Payload,
}

fn read(handle: &Handle) {
    let _ = handle.$getter_call$value();
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_hover_signatures(&[
            ("field_name", "fn value(&self) -> Payload"),
            ("getter_call", "fn value(&self) -> Payload"),
            ("field_type", "struct Payload"),
        ]);
        // Both signatures copy the type. They should lead to a single declaration.
        editor.check_definitions(&[("field_type", Some("Payload")), ("unmapped", None)]);
    });
}

#[test]
fn field_tokens_forwarded_through_a_macro_resolve_to_generated_signatures() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr() ($s:named_struct) => {
        struct ${s.name};
        impl ${s.name} {
            ${for f in s.fields { getter!(${f.name}, ${f.ty}); }}
        }
    };
}
"#,
        r#"
macro_rules! getter {
    ($name:ident, $ty:ty) => {
        fn $name(&self) -> $ty { unimplemented!() }
    };
}

struct Payload;

#[provider::observe]
struct Handle {
    $field_name$value: $field_type$Payload,
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_hover_signatures(&[("field_name", "fn value(&self) -> Payload")]);
        editor.check_definitions(&[("field_type", Some("Payload"))]);
    });
}

#[test]
fn generated_siblings_keep_their_own_attribute_inputs() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr($ty:ident) (fn $name:ident() {}) => { fn $name() -> $ty { unimplemented!() } };
}
"#,
        r#"
struct Left;
struct Right;
struct Host;
struct Other;

macro_rules! generate {
    ($($name:ident: $ty:ident),+) => {
        $(#[provider::observe($ty)] fn $name() {})+
        impl Host {
            $(#[provider::observe($ty)] fn $name() {})+
        }
    };
    (@members $($name:ident: $ty:ident),+) => {
        $(#[provider::observe($ty)] fn $name() {})+
    };
}
macro_rules! forward {
    ($($args:tt)*) => { generate!($($args)*); };
}
forward!(left: $left_type$Left, right: $right_type$Right);
impl Other {
    generate!(@members left: Right, right: Left);
}

fn use_generated() {
    $left$left();
    $right$right();
    Host::$method_left$left();
    Host::$method_right$right();
    Other::$other_left$left();
    Other::$other_right$right();
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        // The free functions expand during collection. The associated functions
        // on Host come from the same invocation, but their attributes run on
        // demand. Other has a separate expansion with the types reversed.
        editor.check_hover_signatures(&[
            ("left", "fn left() -> Left"),
            ("right", "fn right() -> Right"),
            ("method_left", "fn left() -> Left"),
            ("method_right", "fn right() -> Right"),
            ("other_left", "fn left() -> Right"),
            ("other_right", "fn right() -> Left"),
        ]);
        editor.check_definitions(&[("left_type", Some("Left")), ("right_type", Some("Right"))]);
    });
}

#[test]
fn consumed_parameter_navigation_follows_the_unsaved_source() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr(skip($name:ident)) ($item:item) => keep reads { parameter($name); }; }",
        "#[provider::observe(skip(request))] fn process(request: u16, another: u16) {}",
    ));
    let path = fixture.path("src/lib.rs");
    // Only the argument changes. The lowered declaration and all positions are identical.
    let edited = MarkedText::parse(
        "#[provider::observe(skip($read$another))] fn process(request: u16, $declaration$another: u16) {}",
    );
    let source = CapturedSource::new(&path, edited.text()).expect("capture edited source");

    fixture
        .project()
        .with_editor_snapshot(&[source], CancellationToken::new(), |snapshot| {
            let context = snapshot
                .file_context_for_path(&path)?
                .expect("consumer target");
            let targets = snapshot.analysis().goto_definition(
                context.crate_ref,
                context.file,
                edited.marker("read").offset,
            )?;
            let [parameter] = targets.as_slice() else {
                panic!("expected one parameter from the editor source: {targets:?}");
            };
            assert_eq!(parameter.name, "another");
            assert_eq!(
                parameter.span.expect("parameter source range").start,
                edited.marker("declaration").offset
            );
            Ok(())
        })
        .expect("navigate in the unsaved snapshot");
}

struct EditorQueries<'a, 'db> {
    fixture: &'a ProjectFixture,
    snapshot: ProjectSnapshot<'db>,
}

impl EditorQueries<'_, '_> {
    fn position(&self, marker: &str) -> (FileContext, u32) {
        let position = self.fixture.markers().position(marker);
        let context = self
            .snapshot
            .file_context_for_path(self.fixture.path(&position.path))
            .unwrap()
            .unwrap_or_else(|| panic!("expected a source context for {marker}"));
        (context, position.offset)
    }

    fn definitions_at(&self, marker: &str) -> Vec<NavigationTarget> {
        let (context, offset) = self.position(marker);
        self.snapshot
            .analysis()
            .goto_definition(context.crate_ref, context.file, offset)
            .unwrap()
    }

    fn completions_at(&self, marker: &str) -> (u32, CompletionResult) {
        let (context, offset) = self.position(marker);
        let completion = self
            .snapshot
            .analysis()
            .completions_at(CompletionQuery::new(
                context.crate_ref,
                context.file,
                offset,
            ))
            .unwrap();
        (offset, completion)
    }

    /// Each expected prefix is the text a completion would replace. `None` means
    /// the item should be absent, and `Some("")` means insertion at the cursor.
    #[track_caller]
    fn check_completions(&self, cases: &[(&str, &str, Option<&str>)]) {
        for &(marker, label, prefix) in cases {
            let (offset, completion) = self.completions_at(marker);
            let item = completion.items.iter().find(|item| item.label == label);
            assert_eq!(
                item.map(|item| item.edit.unwrap().replace),
                prefix.map(|prefix| Span {
                    start: offset - prefix.len() as u32,
                    end: offset
                }),
                "{marker}: {label}"
            );
        }
    }

    #[track_caller]
    fn check_definitions(&self, cases: &[(&str, Option<&str>)]) {
        for &(marker, expected) in cases {
            let targets = self.definitions_at(marker);
            let names: Vec<_> = targets.iter().map(|target| target.name.as_str()).collect();
            assert_eq!(names.as_slice(), expected.as_slice(), "{marker}");
        }
    }

    fn hover_at(&self, marker: &str) -> Option<HoverInfo> {
        let (context, offset) = self.position(marker);
        self.snapshot
            .analysis()
            .hover(context.crate_ref, context.file, offset)
            .unwrap()
    }

    #[track_caller]
    fn check_hover_signatures(&self, cases: &[(&str, &str)]) {
        for &(marker, signature) in cases {
            let hover = self
                .hover_at(marker)
                .unwrap_or_else(|| panic!("expected hover at {marker}"));
            assert!(
                hover
                    .blocks
                    .iter()
                    .any(|block| block.signature.as_deref() == Some(signature)),
                "{marker}: {hover:?}"
            );
        }
    }

    fn check_notes(&self) {
        // A note can link to a declaration even if its token is just an option key.
        // The policy value also has a Rust read. A flag may have only a hover note.
        self.check_definitions(&[
            ("policy_key", Some("Policy")),
            ("policy_value", Some("Often")),
            ("item_note", Some("Policy")),
            ("body_note", Some("Policy")),
            ("stmt_note", Some("Policy")),
            ("flag_only", None),
            ("bad_note", None),
        ]);
        for (marker, expected) in [
            ("policy_key", "Selects the policy."),
            ("policy_value", "Use for frequent changes."),
            ("flag_only", "Observes this function."),
            ("local_flag", "Observes this function."),
        ] {
            let hover = self
                .hover_at(marker)
                .unwrap_or_else(|| panic!("expected hover at {marker}"));
            assert!(
                hover
                    .blocks
                    .iter()
                    .filter_map(|block| block.docs.as_deref())
                    .any(|docs| docs.contains(expected)),
                "{marker}: {hover:?}"
            );
        }

        // A bad note and a neighboring argument label have no hover. The flag
        // documentation is attached to the two bytes of "on".
        for marker in ["bad_note", "field_label"] {
            assert!(self.hover_at(marker).is_none(), "{marker}");
        }
        let flag = self.hover_at("flag_only").expect("flag documentation");
        assert_eq!(flag.range.expect("flag hover range").len(), 2);
    }

    /// Check the whole edit list, including the text replaced at each marker.
    #[track_caller]
    fn check_rename(&self, start: &str, new_name: &str, expected: &[(&str, &str, &str)]) {
        let (context, offset) = self.position(start);
        let result = self
            .snapshot
            .analysis()
            .rename(
                context.crate_ref,
                context.file,
                offset,
                new_name,
                ReferenceQuery::find_references(&[context.crate_ref], true),
            )
            .unwrap()
            .unwrap_or_else(|| panic!("expected rename from {start}"));
        assert_eq!(
            result.edits.len(),
            expected.len(),
            "{start}: {:?}",
            result.edits
        );
        for (edit, &(marker, old, new)) in result.edits.iter().zip(expected) {
            let (context, at) = self.position(marker);
            assert_eq!(
                (
                    edit.file_id,
                    edit.span.start,
                    edit.old_text.as_str(),
                    edit.new_text.as_str()
                ),
                (context.file, at, old, new),
                "from {start} at {marker}",
            );
        }
    }

    fn check_rename_and_references(&self) {
        // The callback name is written in the string. Renaming the type must
        // leave the `Self` qualifier alone.
        self.check_rename(
            "encode_read",
            "write",
            &[
                ("encode_read", "encode", "write"),
                ("encode_decl", "encode", "write"),
            ],
        );
        self.check_rename(
            "envelope",
            "Wrapper",
            &[
                ("envelope", "Envelope", "Wrapper"),
                ("envelope_impl", "Envelope", "Wrapper"),
            ],
        );

        let analysis = self.snapshot.analysis();

        let (context, declaration) = self.position("parameter_decl");
        let (_, read) = self.position("parameter_read");
        // Starting on the attribute or the declaration must also rename the
        // uses in the body, including those read by function-like macros.
        for start in [read, declaration] {
            let result = analysis
                .rename(
                    context.crate_ref,
                    context.file,
                    start,
                    "updated",
                    ReferenceQuery::find_references(&[context.crate_ref], true),
                )
                .unwrap()
                .expect("rename the parameter");
            for marker in ["parameter_decl", "parameter_read", "bound", "stmt_read"] {
                let (_, at) = self.position(marker);
                assert!(
                    result
                        .edits
                        .iter()
                        .any(|edit| edit.span.start == at && edit.new_text == "updated"),
                    "{marker}"
                );
            }
        }

        let references = analysis
            .references(
                context.crate_ref,
                context.file,
                declaration,
                ReferenceQuery::find_references(&[context.crate_ref], false),
            )
            .unwrap();
        assert!(
            references
                .iter()
                .any(|reference| reference.span.start == read),
            "references include the consumed skip argument"
        );

        let (context, declaration) = self.position("codec_decl");
        let (_, read) = self.position("module_read");
        let crates = [context.crate_ref];
        for (scope, query) in [
            ("crate", ReferenceQuery::find_references(&crates, false)),
            (
                "file",
                ReferenceQuery::file_scoped(context.crate_ref, context.file).without_declarations(),
            ),
        ] {
            let references = analysis
                .references(context.crate_ref, context.file, declaration, query)
                .unwrap();
            assert!(
                references
                    .iter()
                    .any(|reference| reference.file_id == context.file
                        && reference.span.start == read),
                "{scope} references include the module path read by the derive"
            );
        }
    }
}

#[test]
fn expander_reuse_keeps_input_locations_through_save_and_restart() {
    let fixture = ProjectSourceFixture::build(include_str!("editor_queries.fixture"));
    let path = fixture.path("src/lib.rs");
    let original = r#"fn plain() -> u32 { 100 }
#[rustfmt::skip]
fn skipped() -> u32 { 200 }

mod codec {}
#[derive(provider::Constructor, provider::Serialize)]
struct Packet { #[serde(with = "codec")] value: u16 }

#[provider::instrument(skip(request))]
fn process(request: u16) { let _ = Packet::new(request); }
provider::bind!(decl help);
"#;
    fs::write(&path, original).unwrap();
    let mut project = fixture.build_project();
    let check = |snapshot: ProjectSnapshot<'_>, text: &str, field: &str| {
        let FileContext {
            crate_ref, file, ..
        } = snapshot.file_context_for_path(&path).unwrap().unwrap();
        let analysis = snapshot.analysis();
        let offset = |needle: &str| text.find(needle).unwrap() as u32;

        // Both ends of a parameter read move. A read inside a string needs the
        // exact segment of the literal, and the note belongs to a separate bang call.
        for (usage, declaration) in [("request))", "request:"), ("codec\"", "codec {")] {
            let targets = analysis
                .goto_definition(crate_ref, file, offset(usage))
                .unwrap();
            assert_eq!(targets.len(), 1, "{usage}");
            assert_eq!(
                targets[0].span.unwrap().start,
                offset(declaration),
                "{usage}"
            );
        }
        let note = analysis
            .hover(crate_ref, file, offset("help"))
            .unwrap()
            .unwrap();
        assert_eq!(note.range.unwrap().start, offset("help"));
        let hover = analysis
            .hover(crate_ref, file, offset("new("))
            .unwrap()
            .unwrap();
        assert!(
            hover.blocks.iter().any(|block| block
                .signature
                .as_deref()
                .is_some_and(|signature| signature.contains(field))),
            "{hover:?}"
        );
    };
    project.inspect(|snapshot| check(snapshot, original, "value: u16"));

    // Edit a plain function, one with an unknown attribute and one whose
    // attribute reads a parameter. Then move all of the macro inputs.
    let plain = original.replace("100", "101");
    let skipped = plain.replace("200", "201");
    let instrumented = skipped.replace("new(request)", "new(request + 1)");
    let moved =
        format!("// Move the declarations, including their attributes and inputs.\n{instrumented}");
    let profile = ProfileTest::start(profile_descriptors(), "def_map.construction");
    for text in [&plain, &skipped, &instrumented, &moved] {
        project
            .with_editor_snapshot(
                &[CapturedSource::new(&path, text.clone()).unwrap()],
                CancellationToken::new(),
                |snapshot| {
                    check(snapshot, text, "value: u16");
                    Ok(())
                },
            )
            .unwrap();
    }
    fs::write(&path, &moved).unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&path)])
        .unwrap();
    project.inspect(|snapshot| check(snapshot, &moved, "value: u16"));
    drop(project);
    let mut project = fixture.build_project();
    project.inspect(|snapshot| check(snapshot, &moved, "value: u16"));
    assert_eq!(
        profile
            .finish()
            .inner()
            .counter("def_map.construction.import_resolution.runs")
            .unwrap_or_default(),
        0
    );

    // The generated constructor really does depend on this field.
    let changed = moved.replace("value: u16", "value: u32");
    fs::write(&path, &changed).unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&path)])
        .unwrap();
    project.inspect(|snapshot| check(snapshot, &changed, "value: u32"));
}

#[test]
fn qualified_path_completion_in_macro_inputs_edits_only_the_written_prefix() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        r#"macro_rules! observe {
            (show($($arg:expr),*)) => unknown reads { $(expr($arg);)* };
            (row $ty:ty) => unknown reads { ty($ty); };
            (ignore $($arg:tt)*) => { settings::MAX_SIZE };
        }"#,
        r#"
mod settings {
    pub const MAX_SIZE: u32 = 10;
    pub struct Options;
    impl Options { pub fn new() -> Self { Self } }
}
use settings as config;
fn f() {
    let _ = provider::observe!(show(config::MA$prefix$));
    let _ = provider::observe!(show(1, config::$empty$));
    let _ = provider::observe!(show(config::Options::$associated$, 1));
    let _ = provider::observe!(row config::Op$type_prefix$);
    let _ = provider::observe!(row config::$type_empty$);
    let _ = provider::observe!(row Vec<config::$type_argument$>);
    let _ = provider::observe!(ignore config::MA$ignored$);
}
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_completions(&[
            ("prefix", "MAX_SIZE", Some("MA")),
            ("empty", "MAX_SIZE", Some("")),
            ("associated", "new", Some("")),
            ("type_prefix", "Options", Some("Op")),
            ("type_empty", "Options", Some("")),
            ("type_empty", "MAX_SIZE", None),
            ("type_argument", "Options", Some("")),
            ("ignored", "MAX_SIZE", None),
        ]);
    });
}

#[test]
fn member_completion_preserves_reads_and_notes_when_output_is_invalid() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        r#"macro_rules! observe {
            (options $args:tokens) => unknown reads {
                ${for opt in args.entries((value = $v:expr)) { expr(${opt.v}); }}
            };
            ($flag:ident, $ty:ty, $($tail:tt)*) => { fn } reads {
                note($flag, option);
                ty($ty);
                expr($($tail)*);
            };
        }"#,
        r#"
struct Payload;
struct User { name: u32 }
fn f(user: User) {
    let _ = provider::observe!($flag$flag, $ty$Payload, user.$dot$);
    let _ = provider::observe!(options value = $first$user, value = user.$option_dot$);
}
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        for marker in ["dot", "option_dot"] {
            let (_, completion) = editor.completions_at(marker);
            assert!(
                completion.items.iter().any(|item| item.label == "name"),
                "{marker}"
            );
        }
        editor.check_definitions(&[("first", Some("user")), ("ty", Some("Payload"))]);
        let hover = editor.hover_at("flag").expect("option help");
        assert!(
            hover
                .blocks
                .iter()
                .any(|block| block.docs.as_deref() == Some("First description."))
        );
    });
}

#[test]
fn attributes_can_add_siblings_before_the_next_attribute_decides_what_to_keep() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"macro_rules! observe {
            attr(try_remove, $e:tokens) ($f:item) => remove reads { expr($e); };
            attr(first, $e:expr) ($f:fn_item) => keep { struct Extra; } reads { expr($e); };
            attr(conditional) ($f:fn_item) => {
                ${when any f.attrs(rewrite) { fn changed() {} }}
            };
            attr($mode:ident) ($f:item) => match mode {
                (next) => keep { struct Next; };
                (sibling) => keep { fn sibling(&self) {} };
                (after_invalid_read) => keep { fn after_error() {} };
                (invalid_member) => { struct Invalid; };
                (replace) => { fn rewritten() {} };
                (remove) => remove;
                _ => keep;
            };
        }"#,
        r#"
struct Request { id: u32 }
#[provider::observe(first, $request$request.$id$id)]
#[provider::observe(next)]
fn handle(request: Request) {}
#[provider::observe(replace)]
fn old() {}
#[provider::observe(remove)]
fn removed() {}
#[provider::observe(conditional)]
fn original() {}
#[provider::observe(try_remove, x +)]
#[provider::observe(after_invalid_read)]
fn failed_removal() {}
impl Request {
    #[provider::observe(invalid_member)]
    #[provider::observe(sibling)]
    #[provider::observe(remove)]
    fn hidden(&self) {}
}
fn caller(request: Request) {
    request.$sibling$sibling();
    request.$hidden$hidden();
    $call$handle(request);
    let _: $extra$Extra;
    let _: $next$Next;
    $replaced$rewritten();
    $old$old();
    $removed$removed();
    $original$original();
    $failed_removal$failed_removal();
    $after_error$after_error();
}
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_definitions(&[
            ("request", Some("request")),
            ("id", Some("id")),
            ("call", Some("handle")),
            ("extra", Some("Extra")),
            ("next", Some("Next")),
            ("replaced", Some("rewritten")),
            ("old", None),
            ("removed", None),
            ("original", Some("original")),
            ("failed_removal", Some("failed_removal")),
            ("after_error", Some("after_error")),
            ("sibling", Some("sibling")),
            ("hidden", None),
        ]);
    });
}

#[test]
fn rejected_attributes_keep_the_written_function_and_its_scope() {
    let source = r#"
struct Request { id: u32 }
#[provider::observe($request$request.$id$id)]
fn handle(request: Request) {}
#[provider::observe]
fn large() { /* padding */ }
fn other() { $call$large(); }
"#
    .replace("padding", &" ".repeat(140_000));
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"macro_rules! observe {
            attr($e:expr) ($f:item) => { fn } reads { expr($e); };
            attr() ($f:item) => { struct Replacement; };
        }"#,
        &source,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_definitions(&[
            ("call", Some("large")),
            ("request", Some("request")),
            ("id", Some("id")),
        ]);
    });
}

#[test]
fn expander_profile_distinguishes_misses_failures_and_rejected_members() {
    let rule = r#"
macro_rules! observe {
    (unknown) => unknown;
    (broken) => { fn };
    (note $name:ident $description:ident) => unknown reads { note($name, $description); };
    (item) => { struct Extra; };
    (valid) => { fn available() {} };
}
"#;
    let fixture = ProjectFixture::build(&function_fixture_spec(rule, "struct Host;"));
    let path = fixture.path("src/lib.rs");
    let deep = format!("{}0{}", "(".repeat(60), ")".repeat(60));

    // Profile one call at a time. Looking up the method asks the engine to expand
    // the impl, including the case where valid Rust is rejected in member position.
    for (input, expected) in [
        ("miss", "no_match"),
        ("unknown", "unknown"),
        ("note field missing", "evaluation_failed"),
        ("broken", "invalid_output"),
        (&deep, "limit_reached"),
        ("valid", "expanded"),
        ("item", "rejected.member"),
    ] {
        let edited = MarkedText::parse(&format!(
            r#"
struct Host;
impl Host {{ provider::observe!({input}); }}
fn caller() {{ Host::$method$available(); }}
"#
        ));
        let source = CapturedSource::new(&path, edited.text()).unwrap();
        let profile = ProfileTest::start(profile_descriptors(), "def_map.expanders");
        fixture
            .project()
            .with_editor_snapshot(&[source], CancellationToken::new(), |snapshot| {
                let context = snapshot.file_context_for_path(&path)?.unwrap();
                snapshot.analysis().goto_definition(
                    context.crate_ref,
                    context.file,
                    edited.marker("method").offset,
                )?;
                Ok(())
            })
            .unwrap();
        profile.finish().assert_counter_path_satisfies_with_message(
            &format!("def_map.expanders.{expected}"),
            |count| count > 0,
            input,
        );
    }
}

#[test]
fn item_macro_reads_follow_the_written_arguments_in_each_scope() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        r#"
macro_rules! observe {
    (make $name:ident, $ty:ty, $value:expr, $flag:ident) => { fn $name() {} }
        reads { ty($ty); expr($value); note($flag, option); };
    (only $ty:ty) => unknown reads { ty($ty); };
    (broken $ty:ty) => { fn } reads { ty($ty); };
    (copy $ty:ty) => { fn copied(_: $ty) {} } reads { ty($ty); };
    (path $lit:literal) => {} reads { path_in_string($lit, module); };
    (factory $lit:literal) => unknown reads { path_in_string($lit, value); };
    (input $expr:expr) => unknown reads { expr($expr); };
}
"#,
        r#"
struct $decl$Payload { value: usize }
impl $impl_type$Payload {
    fn new() -> $return_type$Payload { loop {} }
}
const DEFAULT: usize = 1;
mod codec {}
struct Host;

macro_rules! pass {
    ($input:ident) => {
        provider::observe!(only $input);
        const NAME: &str = stringify!($input);
    };
}

provider::observe!(make build, $module$Payload, $value$DEFAULT, $note$flag);
provider::observe!(broken $bad_module$Payload);
provider::observe!(copy $copied$Payload);
provider::observe!(path "crate::$path$codec");
provider::observe!(factory "crate::$receiver$Payload::$factory$new");
provider::observe!(input $record$Payload { value: 1 });
pass!($forwarded$Payload);

impl Host {
    provider::observe!(make create, $member$Payload, $member_value$DEFAULT, $member_note$flag);
    provider::observe!(broken $bad_member$Payload);
    pass!($member_forwarded$Payload);
}

fn use_it() {
    $build$build();
    Host::$create$create();
    let _ = provider::observe!(only $body$Payload);
    let _ = provider::observe!(broken $bad_body$Payload);
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        editor.check_definitions(&[
            ("build", Some("build")),
            ("create", Some("create")),
            ("value", Some("DEFAULT")),
            ("member_value", Some("DEFAULT")),
            ("path", Some("codec")),
            ("factory", Some("new")),
        ]);
        for marker in ["note", "member_note"] {
            let hover = editor.hover_at(marker).expect("option documentation");
            assert!(
                hover
                    .blocks
                    .iter()
                    .any(|block| block.docs.as_deref() == Some("First description.")),
                "{marker}: {hover:?}"
            );
        }

        // A copied type and an explicit read describe the same written occurrence.
        // Reads also survive invalid output in modules, impls and function bodies.
        let uses = [
            "impl_type",
            "return_type",
            "module",
            "copied",
            "receiver",
            "record",
            "forwarded",
            "member",
            "member_forwarded",
            "body",
            "bad_module",
            "bad_member",
            "bad_body",
        ];
        let (context, declaration) = editor.position("decl");
        let references = snapshot
            .analysis()
            .references(
                context.crate_ref,
                context.file,
                declaration,
                ReferenceQuery::find_references(&[context.crate_ref], false),
            )
            .unwrap();
        let mut actual: Vec<_> = references.iter().map(|r| r.span.start).collect();
        actual.sort_unstable();
        let mut expected = uses.map(|marker| editor.position(marker).1);
        expected.sort_unstable();
        assert_eq!(actual, expected);
        for marker in uses {
            editor.check_definitions(&[(marker, Some("Payload"))]);
        }
        // The read inside observe! does not account for the other copy in stringify!.
        assert!(
            snapshot
                .analysis()
                .rename(
                    context.crate_ref,
                    context.file,
                    declaration,
                    "Data",
                    ReferenceQuery::find_references(&[context.crate_ref], true),
                )
                .unwrap()
                .is_none()
        );
    });
}

#[test]
fn rename_follows_parameters_and_locals_in_rewritten_functions() {
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        r#"macro_rules! observe {
            attr($($other:ident)?) (fn $name:ident($arg:ident: u32) $body:block) => {
                fn $name($arg: u32) { (|| $body)(); }
                $(fn $other($arg: u32) {})?
            };
        }"#,
        r#"
struct Record { value: u32 }
#[provider::observe]
fn run($param$input: u32) {
    let $local$value = $read$input;
    let _ = Record { $shorthand$value };
}

#[provider::observe(another)]
fn twice($shared$input: u32) { let _ = $use_shared$input; }
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        for start in ["param", "read"] {
            editor.check_rename(
                start,
                "number",
                &[("param", "input", "number"), ("read", "input", "number")],
            );
        }
        for start in ["local", "shorthand"] {
            editor.check_rename(
                start,
                "amount",
                &[
                    ("local", "value", "amount"),
                    ("shorthand", "value", "value: amount"),
                ],
            );
        }
        // Editing the parameter of `twice` would also rename the parameter of `another`.
        for start in ["shared", "use_shared"] {
            let (context, at) = editor.position(start);
            assert!(
                snapshot
                    .analysis()
                    .prepare_rename(context.crate_ref, context.file, at)
                    .unwrap()
                    .is_none(),
                "{start}"
            );
        }
    });
}

#[test]
fn rename_expands_only_the_shorthand_written_in_proc_macro_input() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        r#"macro_rules! observe {
            (construct $name:ident) => { S { $name } };
            (copy $e:expr) => { $e };
            ($e:expr) => unknown reads { expr($e); };
        }"#,
        r#"
use provider::observe;
struct S { $field$value: i32 }
fn example(input: S) {
    let $local$value = 42;
    observe!(S { $read$value });
    observe!(copy S { $copy$value });
    observe!(construct $bare$value);
    observe!({
        let S { $pattern$ref value } = input;
        *value
    });
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        for start in ["local", "read", "copy", "bare"] {
            editor.check_rename(
                start,
                "amount",
                &[
                    ("local", "value", "amount"),
                    ("read", "value", "value: amount"),
                    ("copy", "value", "value: amount"),
                    ("bare", "value", "amount"),
                ],
            );
        }
        editor.check_rename(
            "field",
            "amount",
            &[
                ("field", "value", "amount"),
                ("read", "value", "amount: value"),
                ("copy", "value", "amount: value"),
                ("bare", "value", "amount"),
                ("pattern", "ref value", "amount: ref value"),
            ],
        );
    });
}

#[test]
fn rename_rejects_conflicting_uses_of_a_proc_macro_argument() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        r#"macro_rules! observe {
            ($name:ident) => { fn generated(_: left::$name, _: right::$name) {} };
            (both $name:ident) => { (A { $name }, B { $name }) };
            (unknown $name:ident) => { ($name, missing::$name) };
        }"#,
        r#"
mod left { pub struct $left$Item; }
mod right { pub struct $right$Item; }
provider::observe!($input$Item);

struct A { $a$value: i32 }
struct B { $b$value: i32 }
fn example() {
    let $local$value = 42;
    provider::observe!(both $both$value);
    provider::observe!(unknown $unknown$value);
}
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let editor = EditorQueries {
            fixture: &fixture,
            snapshot,
        };
        // Both records use the same local. The unresolved path adds no
        // conflicting declaration. Each written argument gets one edit.
        editor.check_rename(
            "local",
            "amount",
            &[
                ("local", "value", "amount"),
                ("both", "value", "amount"),
                ("unknown", "value", "amount"),
            ],
        );

        // The same argument supplies two distinct types or two distinct fields.
        for (marker, usage) in [
            ("left", "input"),
            ("right", "input"),
            ("a", "both"),
            ("b", "both"),
        ] {
            let (context, at) = editor.position(marker);
            let crates = [context.crate_ref];
            let query = ReferenceQuery::find_references(&crates, true);
            let references = snapshot
                .analysis()
                .references(context.crate_ref, context.file, at, query)
                .unwrap();
            assert!(
                references
                    .iter()
                    .any(|r| r.span.start == editor.position(usage).1),
                "{marker}"
            );
            assert!(
                snapshot
                    .analysis()
                    .rename(context.crate_ref, context.file, at, "Other", query)
                    .unwrap()
                    .is_none(),
                "{marker}"
            );
        }
    });
}

#[test]
fn bundled_time_macro_keeps_the_format_reference_when_generating_a_module() {
    let (fixture, markers) = fixture_crate_with_markers(include_str!("time.fixture"));
    let fixture = fixture.with_fake_sysroot();
    let project = project_with_bundled_expander(&fixture, "time-macros");
    let path = fixture.path("src/lib.rs");
    let check = |snapshot: ProjectSnapshot<'_>, shift: u32| {
        let context = snapshot.file_context_for_path(&path).unwrap().unwrap();
        let analysis = snapshot.analysis();
        let offset = |marker| markers.position(marker).offset + shift;
        let definition = |marker| {
            analysis
                .goto_definition(context.crate_ref, context.file, offset(marker))
                .unwrap()
        };
        assert_eq!(definition("generated")[0].name, "serialize");
        let declaration = offset("decl");
        let read = offset("read");
        let targets = definition("read");
        assert_eq!(targets.len(), 1);
        let format_span = |start| Span {
            start,
            end: start + "FORMAT".len() as u32,
        };
        assert_eq!(targets[0].file_id, context.file);
        assert_eq!(targets[0].span, Some(format_span(declaration)));
        let hover = analysis
            .hover(context.crate_ref, context.file, read)
            .unwrap()
            .unwrap();
        assert!(
            hover.blocks.iter().any(|block| block
                .signature
                .as_deref()
                .is_some_and(|s| s.contains("const FORMAT:"))),
            "{hover:?}"
        );
        let references = analysis
            .references(
                context.crate_ref,
                context.file,
                declaration,
                ReferenceQuery::find_references(&[context.crate_ref], false),
            )
            .unwrap();
        assert_eq!(references.len(), 1);
        assert_eq!(references[0].file_id, context.file);
        assert_eq!(references[0].span, format_span(read));

        // The rule consumes FORMAT without copying it into the generated module.
        let rename = analysis
            .rename(
                context.crate_ref,
                context.file,
                declaration,
                "NEW_FORMAT",
                ReferenceQuery::find_references(&[context.crate_ref], true),
            )
            .unwrap()
            .expect("rename the written macro argument");
        assert_eq!(rename.edits.len(), 2);
        for (edit, start) in rename.edits.iter().zip([declaration, read]) {
            assert_eq!(edit.file_id, context.file);
            assert_eq!(edit.span, format_span(start));
            assert_eq!(edit.old_text, "FORMAT");
            assert_eq!(edit.new_text, "NEW_FORMAT");
        }
    };
    project.inspect(|snapshot| check(snapshot, 0));
    let prefix = "// Move both ends of the reference.\n";
    let moved = format!("{prefix}{}", fs::read_to_string(&path).unwrap());
    project
        .with_editor_snapshot(
            &[CapturedSource::new(&path, moved).unwrap()],
            CancellationToken::new(),
            |snapshot| {
                check(snapshot, prefix.len() as u32);
                Ok(())
            },
        )
        .unwrap();
}
