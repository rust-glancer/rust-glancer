use std::fs;

use expect_test::expect;
use rg_profile::test_support::ProfileTest;

use super::utils::{HostFixture, HostObservation};
use crate::{
    Project, SavedFileChange, profile_descriptors,
    testonly::{ProjectFixture, ProjectSourceFixture},
};

mod editor_queries;
mod pest;
mod rename;
mod sqlx;
mod utils;

fn attribute_fixture_spec(rule: &str, source: &str) -> String {
    expander_fixture_spec(
        "attribute",
        "#[proc_macro_attribute] pub fn observe(_: proc_macro::TokenStream, item: proc_macro::TokenStream) -> proc_macro::TokenStream { item }",
        rule,
        source,
    )
}

fn function_fixture_spec(rule: &str, source: &str) -> String {
    expander_fixture_spec(
        "function",
        "#[proc_macro] pub fn observe(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }",
        rule,
        source,
    )
}

fn expander_fixture_spec(kind: &str, provider: &str, rule: &str, source: &str) -> String {
    format!(
        r##"
//- /Cargo.toml
[package]
name = "consumer"
version = "0.1.0"
edition = "2024"
[dependencies]
provider = {{ path = "provider" }}
//- /provider/Cargo.toml
[package]
name = "provider"
version = "1.0.0"
edition = "2024"
[lib]
proc-macro = true
//- /provider/src/lib.rs
extern crate proc_macro;
{provider}
//- /.rust-glancer/config.toml
[proc-macros]
bundles = ["expanders"]
//- /expanders/bundle.toml
format = 1
edition = "2024"
[descriptions]
option = "First description."
[applies]
package = "provider"
source = "path:provider"
version = ">=1"
[[macros]]
kind = {kind:?}
export = "observe"
rules = "observe.rge"
//- /expanders/observe.rge
{rule}
//- /src/lib.rs
{source}
"##
    )
}

#[test]
fn replacement_attribute_can_resolve_through_a_generated_import() {
    let fixture = HostFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => { pub struct Replacement; }; }",
        r#"
macro_rules! import_attribute {
    () => { use provider::observe as rewrite; };
}
import_attribute!();
#[rewrite]
pub mod Original {}
"#,
    ));

    fixture.check(
        &[
            HostObservation::workspace_symbols("Original"),
            HostObservation::workspace_symbols("Replacement"),
        ],
        expect![[r#"
            workspace symbols `Original`
            - <none>

            workspace symbols `Replacement`
            - struct Replacement @ consumer[lib] src/lib.rs
        "#]],
    );
}

#[test]
fn replacement_attribute_can_resolve_through_a_held_back_import() {
    let fixture = HostFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => { pub struct Replacement; }; }",
        r#"
#[rustfmt::skip]
use provider::observe as rewrite;

#[rewrite]
pub mod Original {}
"#,
    ));

    fixture.check(
        &[
            HostObservation::workspace_symbols("Original"),
            HostObservation::workspace_symbols("Replacement"),
        ],
        expect![[r#"
            workspace symbols `Original`
            - <none>

            workspace symbols `Replacement`
            - struct Replacement @ consumer[lib] src/lib.rs
        "#]],
    );
}

#[test]
fn macro_use_keeps_definitions_delayed_by_attributes() {
    // An unrelated expander makes the collector wait for attribute resolution.
    let fixture = HostFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => keep; }",
        r#"
#[macro_use]
mod macros;

make!();
select!();

//- /src/macros.rs
#[rustfmt::skip]
macro_rules! make { () => { pub struct FromDelayed; }; }

#[rustfmt::skip]
macro_rules! select { () => { pub struct FromEarlier; }; }
macro_rules! select { () => { pub struct FromLater; }; }
"#,
    ));

    fixture.check(
        &[HostObservation::workspace_symbols("From")],
        expect![[r#"
            workspace symbols `From`
            - struct FromDelayed @ consumer[lib] src/lib.rs
            - struct FromLater @ consumer[lib] src/lib.rs
        "#]],
    );
}

#[test]
fn deferred_modules_stop_file_cycles_but_can_share_a_file() {
    // Even an unrelated expander delays these modules until the attributes are resolved.
    let fixture = HostFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => { pub struct Replacement; }; }",
        r#"
#[rustfmt::skip]
#[path = "shared.rs"]
pub mod left;
#[rustfmt::skip]
#[path = "shared.rs"]
pub mod right;

pub struct Root;
pub fn check(_: left::Sha$left$red, _: right::Sha$right$red, _: right::again::Ro$cycle$ot) {}

//- /src/shared.rs
pub struct Shared;
#[rustfmt::skip]
#[path = "lib.rs"]
pub mod again;
"#,
    ));

    fixture.check(
        &[
            HostObservation::type_names_at("left", "consumer", "left"),
            HostObservation::type_names_at("right", "consumer", "right"),
            HostObservation::type_names_at("cycle", "consumer", "cycle"),
        ],
        expect![[r#"
            type names at `left`
            - Shared

            type names at `right`
            - Shared

            type names at `cycle`
            - <none>
        "#]],
    );
}

#[test]
fn attribute_with_invalid_output_keeps_the_written_item() {
    let fixture = HostFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => { pub struct Replacement; fn }; }",
        "#[provider::observe] pub struct Original;",
    ));

    fixture.check(
        &[
            HostObservation::workspace_symbols("Original"),
            HostObservation::workspace_symbols("Replacement"),
        ],
        expect![[r#"
            workspace symbols `Original`
            - struct Original @ consumer[lib] src/lib.rs

            workspace symbols `Replacement`
            - <none>
        "#]],
    );
}

#[test]
fn generated_module_macro_branches_share_the_expander_budget() {
    let profile = ProfileTest::start(profile_descriptors(), "def_map.expanders");
    // Each branch fits on its own. Two branches from the same attribute exhaust its budget.
    let source = r#"
macro_rules! empty {
    () => {};
}
macro_rules! declare {
    ($name:ident) => { pub struct $name; };
}
macro_rules! branch {
    ($name:ident, $leaf:ident) => {
        pub struct $name;
        /* sibling calls */
        declare!($leaf);
    };
}

#[provider::observe(batch)]
mod Crowded {}

#[provider::observe(single)]
mod Independent {}
"#
    .replace("/* sibling calls */", &"empty!();\n".repeat(160));
    let fixture = HostFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr(batch) ($item:item) => {
        branch!(FirstBranch, FirstLeaf);
        branch!(SecondBranch, SecondLeaf);
    };
    attr(single) ($item:item) => {
        branch!(SingleBranch, SingleLeaf);
    };
}
"#,
        &source,
    ));

    fixture.check(
        &[
            HostObservation::workspace_symbols("SecondBranch"),
            HostObservation::workspace_symbols("SecondLeaf"),
            HostObservation::workspace_symbols("SingleLeaf"),
        ],
        expect![[r#"
            workspace symbols `SecondBranch`
            - struct SecondBranch @ consumer[lib] src/lib.rs

            workspace symbols `SecondLeaf`
            - <none>

            workspace symbols `SingleLeaf`
            - struct SingleLeaf @ consumer[lib] src/lib.rs
        "#]],
    );
    profile
        .finish()
        .assert_counter_path_satisfies("def_map.expanders.rejected.limit", |count| count > 0);
}

#[test]
fn forwarding_attribute_is_removed_before_the_next_rule_replaces_the_item() {
    let fixture = HostFixture::build(&attribute_fixture_spec(
        r#"
macro_rules! observe {
    attr(forward) ($item:item) => keep;
    attr(replace) (#[provider::observe(later)] pub struct Original;) => {
        pub struct Replacement;
    };
    attr(later) ($item:item) => { pub struct Later; };
}
"#,
        r#"
#[provider::observe(forward)]
#[provider::observe(replace)]
#[provider::observe(later)]
pub struct Original;
"#,
    ));

    fixture.check(
        &[
            HostObservation::workspace_symbols("Original"),
            HostObservation::workspace_symbols("Replacement"),
            HostObservation::workspace_symbols("Later"),
        ],
        expect![[r#"
            workspace symbols `Original`
            - <none>

            workspace symbols `Replacement`
            - struct Replacement @ consumer[lib] src/lib.rs

            workspace symbols `Later`
            - <none>
        "#]],
    );
}

#[test]
fn union_derive_runs_alongside_an_unhandled_attribute() {
    let fixture = HostFixture::build(&expander_fixture_spec(
        "derive",
        r#"
#[proc_macro_derive(observe)]
pub fn observe(_: proc_macro::TokenStream) -> proc_macro::TokenStream { proc_macro::TokenStream::new() }
"#,
        "macro_rules! observe { derive() ($item:item) => { pub struct Generated; }; }",
        r#"
#[rustfmt::skip]
#[cfg_attr(all(), derive(provider::observe))]
pub union Value { pub number: u32 }
"#,
    ));

    fixture.check(
        &[HostObservation::workspace_symbols("Generated")],
        expect![[r#"
            workspace symbols `Generated`
            - struct Generated @ consumer[lib] src/lib.rs
        "#]],
    );
}

#[test]
fn outer_derive_helper_is_visible_to_rules_after_its_derive() {
    let fixture = HostFixture::build(&expander_fixture_spec(
        "attribute",
        r#"
use proc_macro::TokenStream;

#[proc_macro_derive(WithHelper, attributes(helper))]
pub fn derive(_: TokenStream) -> TokenStream { TokenStream::new() }

#[proc_macro_attribute]
pub fn observe(_: TokenStream, item: TokenStream) -> TokenStream { item }
"#,
        r#"
macro_rules! observe {
    attr() (#[derive(provider::WithHelper)] pub struct Before;) => { pub struct HiddenHelper; };
    attr() (#[derive(provider::WithHelper)] #[helper] pub struct After;) => { pub struct VisibleHelper; };
    attr() ($item:item) => { pub struct UnexpectedInput; };
}
"#,
        r#"
use provider::observe as helper;

#[helper]
#[derive(provider::WithHelper)]
#[provider::observe]
pub struct Before;

#[derive(provider::WithHelper)]
#[helper]
#[provider::observe]
pub struct After;
"#,
    ));

    fixture.check(
        &[
            HostObservation::workspace_symbols("Helper"),
            HostObservation::workspace_symbols("UnexpectedInput"),
        ],
        expect![[r#"
            workspace symbols `Helper`
            - struct HiddenHelper @ consumer[lib] src/lib.rs
            - struct VisibleHelper @ consumer[lib] src/lib.rs

            workspace symbols `UnexpectedInput`
            - <none>
        "#]],
    );
}

#[test]
fn local_registry_edits_take_effect_on_workspace_reindex() {
    let fixture = ProjectSourceFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => { pub struct FirstSelection; }; }",
        "#[provider::observe] pub mod Original {}",
    ));
    let mut project = fixture.build_project();
    let visible = |project: &Project, name| {
        project.inspect(|snapshot| {
            !snapshot
                .analysis()
                .workspace_symbols(name)
                .unwrap()
                .is_empty()
        })
    };
    assert!(visible(&project, "FirstSelection"));

    let rule = fixture.path("expanders/observe.rge");
    fs::write(
        &rule,
        "macro_rules! observe { attr() ($m:item) => { pub struct UpdatedSelection; }; }",
    )
    .unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(rule)])
        .unwrap();
    assert!(visible(&project, "FirstSelection"));
    assert!(!visible(&project, "UpdatedSelection"));

    project.reindex_workspace().unwrap();
    assert!(!visible(&project, "FirstSelection"));
    assert!(visible(&project, "UpdatedSelection"));

    let config = fixture.path(".rust-glancer/config.toml");
    fs::write(&config, "[proc-macros]\nbundles = []\n").unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(config)])
        .unwrap();
    assert!(visible(&project, "UpdatedSelection"));

    project.reindex_workspace().unwrap();
    assert!(!visible(&project, "UpdatedSelection"));
    assert!(visible(&project, "Original"));
}

#[test]
fn disabling_an_incompatible_expander_allows_reindexing() {
    let fixture = ProjectSourceFixture::build(&attribute_fixture_spec(
        "macro_rules! observe { attr() ($m:item) => { pub struct Generated; }; }",
        "#[provider::observe] pub mod Original {}",
    ));
    let mut project = fixture.build_project();
    let manifest = fixture.path("expanders/bundle.toml");
    fs::write(
        &manifest,
        format!(
            "expander-language = '2.0'\n{}",
            fs::read_to_string(&manifest).unwrap()
        ),
    )
    .unwrap();

    let error = project.reindex_workspace().unwrap_err();
    assert!(format!("{error:#}").contains("unsupported expander-language"));

    fs::write(
        fixture.path(".rust-glancer/config.toml"),
        r#"[proc-macros]
bundles = ["expanders"]
[[proc-macros.disable]]
package = "provider"
source = "path:provider"
version = ">=1"
kind = "attribute"
export = "observe"
"#,
    )
    .unwrap();

    project.reindex_workspace().unwrap();
    project.inspect(|snapshot| {
        let analysis = snapshot.analysis();
        assert!(analysis.workspace_symbols("Generated").unwrap().is_empty());
        assert!(!analysis.workspace_symbols("Original").unwrap().is_empty());
    });
}

#[test]
fn consumed_macro_input_does_not_change_the_expanded_const_value() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        "macro_rules! observe { ($input:expr) => { 7 } reads { expr($input); }; }",
        "pub const $value$VALUE: usize = provider::observe!(23);",
    ));

    fixture.project().inspect(|snapshot| {
        let ctx = snapshot
            .file_context_for_path(fixture.path("src/lib.rs"))
            .unwrap()
            .unwrap();
        let hover = snapshot
            .analysis()
            .hover(
                ctx.crate_ref,
                ctx.file,
                fixture.markers().position("value").offset,
            )
            .unwrap()
            .unwrap();
        assert!(
            hover.blocks.iter().any(|block| {
                block.signature.as_deref().is_some_and(|signature| {
                    signature.trim_end() == "pub const VALUE: usize = provider::observe!(23); // 7"
                })
            }),
            "{hover:?}"
        );
    });
}

#[test]
fn type_macro_inputs_resolve_in_the_written_scope() {
    let fixture = ProjectFixture::build(&function_fixture_spec(
        "macro_rules! observe { ($input:expr) => { usize } reads { expr($input); }; }",
        r#"
struct Value;
impl Value { fn len(&self) -> usize { 0 } }
fn use_value(value: Value) {
    let _: provider::observe!(value.$read$len()) = 0;
}
"#,
    ));

    fixture.project().inspect(|snapshot| {
        let ctx = snapshot
            .file_context_for_path(fixture.path("src/lib.rs"))
            .unwrap()
            .unwrap();
        let definitions = snapshot
            .analysis()
            .goto_definition(
                ctx.crate_ref,
                ctx.file,
                fixture.markers().position("read").offset,
            )
            .unwrap();
        assert_eq!(
            definitions
                .iter()
                .map(|item| item.name.as_str())
                .collect::<Vec<_>>(),
            ["len"]
        );
    });
}

#[test]
fn nested_calls_in_a_body_generated_by_an_expander_share_its_limit() {
    use std::collections::BTreeMap;

    use rg_body_ir::BodyReader;
    use rg_ir_model::{BindingId, PrimitiveTy, UnsignedIntTy};
    use rg_semantic_ir::SourceSelection;
    use rg_ty::Ty;

    let rule = r#"
macro_rules! observe {
    attr(many) ($s:item) => {
        fn heavy() {
            fn deferred() { let later = typed!(); }
            let first = typed!();
            /* siblings */
            let last = typed!();
            let excess = typed!();
        }
    };
    attr(one) ($s:item) => { fn light() { let independent = typed!(); } };
}"#
    .replace("/* siblings */", &"let _ = typed!();\n".repeat(254));
    let fixture = ProjectFixture::build(&attribute_fixture_spec(
        &rule,
        r#"
macro_rules! typed { () => { 0u16 }; }
#[provider::observe(many)] struct A;
#[provider::observe(one)] struct B;
"#,
    ));
    fixture.project().inspect(|snapshot| {
        let ctx = snapshot
            .file_context_for_path(fixture.path("src/lib.rs"))
            .unwrap()
            .unwrap();
        let reader = BodyReader::new(snapshot.query_context(), snapshot.declarations());
        let mut types = BTreeMap::new();
        for (_, body) in reader.bodies(ctx.crate_ref, SourceSelection::All).unwrap() {
            for (index, binding) in body.bindings().iter().enumerate() {
                if let Some(name) = &binding.name {
                    types.insert(name.as_str(), body.binding_ty(BindingId(index)).unwrap());
                }
            }
        }
        let u16_ty = Ty::Primitive(PrimitiveTy::UnsignedInt(UnsignedIntTy::U16));
        for (name, expected) in [
            ("first", &u16_ty),
            ("last", &u16_ty),
            ("excess", &Ty::Unknown),
            ("later", &Ty::Unknown),
            ("independent", &u16_ty),
        ] {
            assert_eq!(types.get(name).copied(), Some(expected), "{name}");
        }
    });
}
