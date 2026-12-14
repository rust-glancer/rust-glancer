mod utils;

use std::{fmt::Write as _, fs, thread};

use rg_builtin_proc_macros::BuiltinProcMacro;

use self::utils::{RegistryFixture, export_names, select};
use crate::{
    ProcExpander,
    registry::{
        DisabledExpander, ProcExpanderRegistry, ProcExpanderRegistryOptions, SelectedExpander,
    },
};

#[test]
fn sqlx_builtin_follows_bundled_rule_selection() {
    let fixture = RegistryFixture::new(
        r#"
//- /local/bundle.toml
format = 1
edition = "2024"
[applies]
package = "sqlx-macros"
source = "crates-io"
version = ">=0.8"
[[macros]]
kind = "function"
export = "expand_query"
rules = "rules.rge"
//- /local/rules.rge
macro_rules! expand_query { ($($input:tt)*) => opaque(u8); }
"#,
    );
    let bundled = fixture.load([]);
    let sqlx = |registry: &ProcExpanderRegistry, version: &str| {
        select(registry, "sqlx-macros", version, "crates-io", &["macros"])
            .expect("select SQLx rules")
    };
    for (version, expected) in [
        ("0.8.6", Some(BuiltinProcMacro::SqlxQuery)),
        ("0.9.0", Some(BuiltinProcMacro::SqlxQuery)),
        ("0.10.0", None),
        ("1.0.0", None),
    ] {
        let selected = sqlx(&bundled, version);
        let query = selected
            .iter()
            .find(|rule| rule.definition.export.as_str() == "expand_query")
            .expect("the registry supplies the query rule");
        assert_eq!(query.builtin, expected, "{version}");
    }
    let disabled = DisabledExpander::new(
        "sqlx-macros",
        "crates-io",
        ">=0.8",
        "function",
        "expand_query",
    )
    .expect("valid disable rule");
    assert!(!export_names(&sqlx(&fixture.load([disabled]), "0.8.6")).contains(&"expand_query"));

    let fixture = fixture.with_sources(&["local"], &[]);
    let local = fixture.load([]);
    let selected = sqlx(&local, "0.8.6");
    let query = selected
        .iter()
        .find(|rule| rule.definition.export.as_str() == "expand_query")
        .expect("the override supplies a query rule");
    assert!(query.definition.rules.contains("opaque(u8)"));
    assert_eq!(query.builtin, None);
}

fn disable_primary() -> DisabledExpander {
    DisabledExpander::new("provider", "crates-io", ">=2", "derive", "Primary").unwrap()
}

fn layered_registry() -> RegistryFixture {
    let fixture = RegistryFixture::new(
        r#"
//- /central/index.toml
format = 1
[packages]
provider = ["one", "two"]
"#,
    )
    .with_sources(&["local"], &["central"]);
    fixture.derive_bundle("local", "provider", "Primary");
    fixture.derive_bundle("central/one", "provider", "Primary");
    fixture.derive_bundle("central/two", "provider", "Sibling");
    fixture
}

fn workspace_bundle(export: &str) -> RegistryFixture {
    let fixture = RegistryFixture::new("").with_sources(&["local"], &[]);
    fixture.derive_bundle("local", "provider", export);
    fixture
}

fn select_provider(
    fixture: &RegistryFixture,
    disable: impl IntoIterator<Item = DisabledExpander>,
) -> anyhow::Result<Vec<SelectedExpander>> {
    select(
        &fixture.load(disable),
        "provider",
        "2.1.0",
        "crates-io",
        &[],
    )
}

#[test]
fn bundles_apply_to_the_defining_package_version_and_source() {
    let fixture = layered_registry();
    let registry = fixture.load([]);

    for (version, source, expected) in [
        ("1.1.99", "crates-io", &[][..]),
        ("1.2.0", "crates-io", &["Primary", "Sibling"]),
        ("7.0.0", "crates-io", &["Primary", "Sibling"]),
        ("7.1.0-beta.1", "crates-io", &[]),
        ("7.0.0", "registry+https://private.example", &[]),
    ] {
        let selection = select(&registry, "provider", version, source, &[]).unwrap();
        assert_eq!(
            export_names(&selection),
            expected,
            "{version} from {source}"
        );
    }
}

#[test]
fn workspace_rules_win_and_disables_apply_to_all_sources() {
    let fixture = layered_registry();
    fixture.write(
        "local/rules.rge",
        "macro_rules! Primary { derive() ($item:item) => { struct Local; }; }",
    );
    // The lower priority rule is unnecessary even if its file cannot be read.
    fs::remove_file(fixture.path("central/one/rules.rge")).unwrap();

    let enabled = select_provider(&fixture, []).unwrap();
    assert_eq!(export_names(&enabled), ["Primary", "Sibling"]);
    assert!(enabled[0].definition.rules.contains("struct Local;"));

    let disabled = select_provider(&fixture, [disable_primary()]).unwrap();
    assert_eq!(export_names(&disabled), ["Sibling"]);
}

#[cfg(unix)]
#[test]
fn directory_registry_keeps_bundle_and_rule_reads_within_their_owners() {
    use std::os::unix::fs::symlink;

    let fixture = layered_registry();
    let bundle = fixture.path("central/two");
    let rule = bundle.join("rules.rge");
    let outside_rule = fixture.path("central/sibling.rge");

    // The rule stays in the registry, but leaves its bundle.
    fs::rename(&rule, &outside_rule).unwrap();
    symlink(&outside_rule, &rule).unwrap();
    let error = select_provider(&fixture, []).unwrap_err();
    assert!(format!("{error:#}").contains("registry file escapes its bundle"));

    // Put the rule back, then move the entire bundle outside the registry.
    fs::remove_file(&rule).unwrap();
    fs::rename(&outside_rule, &rule).unwrap();
    let outside_bundle = fixture.path("outside-bundle");
    fs::rename(&bundle, &outside_bundle).unwrap();
    symlink(&outside_bundle, &bundle).unwrap();
    let error = select_provider(&fixture, []).unwrap_err();
    assert!(format!("{error:#}").contains("bundle escapes its registry"));
}

#[test]
fn raw_export_spellings_share_selection_and_configuration() {
    let fixture = workspace_bundle("r#Primary");
    assert_eq!(
        export_names(&select_provider(&fixture, []).unwrap()),
        ["Primary"]
    );

    assert!(
        select_provider(&fixture, [disable_primary()])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn a_raw_export_conflicts_with_its_plain_spelling() {
    let fixture = workspace_bundle("Primary");
    fixture.append(
        "local/bundle.toml",
        r#"
[[macros]]
kind = "derive"
export = "r#Primary"
rules = "rules.rge"
"#,
    );

    let error = select_provider(&fixture, []).unwrap_err();
    assert!(format!("{error:#}").contains("duplicate export Primary"));
}

#[test]
fn workspace_registries_are_explicit_and_override_individual_bundled_exports() {
    let fixture = RegistryFixture::new(
        r#"
//- /private/index.toml
format = 1
[packages]
derive_more-impl = ["ctor"]
"#,
    );
    fixture.derive_bundle("private/ctor", "derive_more-impl", "Constructor");

    let consumer = fixture.path("consumer");
    let selected = |paths: &[&str]| {
        let registry = ProcExpanderRegistry::load(
            &consumer,
            ProcExpanderRegistryOptions {
                registries: paths.iter().map(|path| consumer.join(path)).collect(),
                ..Default::default()
            },
        )
        .unwrap();
        select(&registry, "derive_more-impl", "2.2.0", "crates-io", &[]).unwrap()
    };
    let shipped = selected(&[]);
    assert!(export_names(&shipped).contains(&"Constructor"));
    assert!(export_names(&shipped).contains(&"From"));

    ProcExpanderRegistry::pack(
        &fixture.path("private"),
        &fixture.path("consumer/.rust-glancer/central.rgpack"),
    )
    .unwrap();
    assert_eq!(selected(&[]), shipped, "the archive is not configured yet");

    fixture.write(
        "private/ctor/rules.rge",
        "macro_rules! Constructor { derive() ($item:item) => { struct Edited; }; }",
    );
    let mut winners = String::new();
    for (label, paths) in [
        ("archive only", &[".rust-glancer/central.rgpack"][..]),
        ("directory only", &["../private"]),
        (
            "directory first",
            &["../private", ".rust-glancer/central.rgpack"],
        ),
        (
            "archive first",
            &[".rust-glancer/central.rgpack", "../private"],
        ),
    ] {
        let selection = selected(paths);
        assert_eq!(export_names(&selection), export_names(&shipped), "{label}");
        for (expander, original) in selection.iter().zip(&shipped) {
            if expander.definition.export == "Constructor" {
                writeln!(winners, "{label}\n  {}", expander.definition.rules.trim())
                    .expect("writing to a string succeeds");
            } else {
                assert_eq!(expander, original, "{label}");
            }
        }
    }
    expect_test::expect![[r#"
        archive only
          macro_rules! Constructor { derive() ($item:item) => { struct Made; }; }
        directory only
          macro_rules! Constructor { derive() ($item:item) => { struct Edited; }; }
        directory first
          macro_rules! Constructor { derive() ($item:item) => { struct Edited; }; }
        archive first
          macro_rules! Constructor { derive() ($item:item) => { struct Made; }; }
    "#]]
    .assert_eq(&winners);
}

#[test]
fn an_incompatible_export_can_be_disabled() {
    let fixture = workspace_bundle("Primary");
    let path = "local/bundle.toml";
    fixture.write(
        path,
        format!("expander-language = '2.0'\n{}", fixture.read(path)),
    );
    fs::remove_file(fixture.path("local/rules.rge")).unwrap();

    let error = select_provider(&fixture, []).unwrap_err();
    assert!(format!("{error:#}").contains("unsupported expander-language"));

    assert!(
        select_provider(&fixture, [disable_primary()])
            .unwrap()
            .is_empty()
    );
}

#[test]
fn matching_bundles_in_one_source_report_a_conflict() {
    let fixture = layered_registry().with_sources(&[], &["central"]);
    fixture.derive_bundle("central/two", "provider", "Primary");

    let error = format!("{:#}", select_provider(&fixture, []).unwrap_err());
    for expected in [
        "conflicting expanders for provider::Primary",
        "central/one",
        "central/two",
    ] {
        assert!(error.contains(expected), "{error}");
    }
}

#[test]
fn publishing_checks_overlaps_even_when_no_test_uses_the_conflicting_version() {
    let fixture = RegistryFixture::new(
        r#"
//- /index.toml
format = 1
[packages]
provider = ["one", "two"]
"#,
    );
    for directory in ["one", "two"] {
        fixture.derive_bundle(directory, "provider", "Primary");
    }
    let template = fixture.read("one/bundle.toml");
    let write = |directory: &str, version: &str, requirements: &str| {
        let manifest = template.replace(">=1.2", version);
        fixture.write(
            &format!("{directory}/bundle.toml"),
            format!("{manifest}{requirements}\n"),
        );
    };
    let root = fixture.path("");

    for (left, right, req_left, req_right, conflict) in [
        (
            ">1.2, <2",
            "1.*",
            "features = ['x']",
            "features = ['y']",
            Some("1.3.0"),
        ),
        (">=1, <2", "^2.0", "", "", None),
        (
            ">1.2.3-alpha, <1.2.3",
            ">=1.2.3-alpha, <1.2.3",
            "",
            "",
            Some("1.2.3-alpha.0"),
        ),
        (
            ">=1, <2",
            ">=1",
            "target = { target_os = 'none' }",
            "target = { target_os = 'linux' }",
            None,
        ),
        (
            "~1.2",
            "=1.2.9",
            "target = { target_feature = 'avx' }",
            "target = { target_feature = 'sse' }",
            Some("1.2.9"),
        ),
    ] {
        write("one", left, req_left);
        write("two", right, req_right);
        let result = ProcExpanderRegistry::pack(&root, &fixture.path("registry.rgpack"));
        if let Some(version) = conflict {
            let error = result.unwrap_err().to_string();
            assert!(
                error.contains(&format!("claim provider::Primary at {version}")),
                "{error}"
            );
        } else {
            result.unwrap();
        }
    }
}

#[test]
fn publishing_checks_treat_a_crate_directory_and_its_manifest_as_the_same_source() {
    let fixture = RegistryFixture::new(
        r#"
//- /index.toml
format = 1
[packages]
provider = ["one", "two"]
"#,
    );
    for (bundle, source) in [
        ("one", "path:provider"),
        ("two", "path:provider/Cargo.toml"),
    ] {
        fixture.derive_bundle(bundle, "provider", "Primary");
        let path = format!("{bundle}/bundle.toml");
        fixture.write(&path, fixture.read(&path).replace("crates-io", source));
    }

    let error = ProcExpanderRegistry::pack(&fixture.path(""), &fixture.path("registry.rgpack"))
        .unwrap_err();
    assert!(
        error
            .to_string()
            .contains("bundles one and two both claim provider::Primary")
    );
}

#[test]
fn cases_cover_conditional_exports_and_their_rust_positions() {
    let fixture = RegistryFixture::new(
        r#"
//- /index.toml
format = 1
[packages]
provider = ["expanders/provider/v1"]

//- /upstream/provider/v1/Cargo.lock
[[package]]
name = "provider"
version = "1.0.0"

//- /expanders/provider/v1/bundle.toml
format = 1
edition = "2024"
[applies]
package = "provider"
source = "registry+https://company.example/index"
version = ">=1"
[[macros]]
kind = "function"
export = "value"
rules = "value.rge"
[[macros]]
kind = "function"
export = "item"
rules = "item.rge"
version = ">=2"
features = ["enabled"]
target = { target_os = "none" }

//- /expanders/provider/v1/value.rge
macro_rules! value { () => { 1 }; }
//- /expanders/provider/v1/item.rge
macro_rules! item { () => { struct Generated; }; }

//- /expanders/provider/v1/test_cases.toml
version = "1.0.0"
source = "registry+https://company.example/index"
[[case]]
name = "value"
export = "value"
input = ""
contains = ["1"]
"#,
    );
    let root = fixture.path("");

    let error = format!("{:#}", ProcExpanderRegistry::check(&root, &[]).unwrap_err());
    assert!(
        error.contains("expanders/provider/v1") && error.contains("untested exports"),
        "{error}"
    );

    fixture.append(
        "expanders/provider/v1/test_cases.toml",
        r#"
[[case]]
name = "item on embedded targets"
export = "item"
version = "2.0.0"
features = ["enabled"]
target = { target_os = "none" }
position = "items"
input = ""
contains = ["structGenerated;"]
"#,
    );
    assert_eq!(ProcExpanderRegistry::check(&root, &[]).unwrap(), 2);
}

#[test]
fn a_targeted_check_skips_unrelated_bundles() {
    let fixture = RegistryFixture::new(
        r#"
//- /index.toml
format = 1
[packages]
provider = ["good"]
unrelated = ["broken", "missing"]

//- /good/test_cases.toml
version = "1.2.0"
editor_only_reason = "This fixture tests registry selection."
[[case]]
export = "Primary"
input = "struct Example;"
contains = ["structMade;"]
"#,
    );
    fixture.derive_bundle("good", "provider", "Primary");
    fixture.derive_bundle("broken", "unrelated", "Broken");
    fixture.write("broken/rules.rge", "invalid rule");

    let root = fixture.path("");
    assert_eq!(
        ProcExpanderRegistry::check(&root, &["good".into()]).unwrap(),
        1
    );
    // Both full checks should report the first broken rule, even if a worker
    // notices the missing directory first.
    for error in [
        ProcExpanderRegistry::check(&root, &[]).unwrap_err(),
        ProcExpanderRegistry::pack(&root, &fixture.path("registry.rgpack")).unwrap_err(),
    ] {
        assert!(format!("{error:#}").contains("invalid expander Broken"));
    }
}

#[test]
fn every_bundled_expander_compiles() {
    let workspace = tempfile::tempdir().unwrap();
    let registry = ProcExpanderRegistry::load(workspace.path(), Default::default()).unwrap();
    // Nextest runs other tests alongside this one. Leave them CPU time even on
    // machines where Rayon could finish this test faster with more workers.
    let workers = thread::available_parallelism().unwrap().get().min(4);
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(workers)
        .build()
        .unwrap();
    pool.install(|| {
        for snapshot in &registry.registries {
            snapshot.visit_checked_bundles(&[], |_, _| Ok(())).unwrap();
        }
    });
}

#[test]
fn shared_rules_specialize_patterns_and_output_for_each_enabled_export() {
    let fixture = RegistryFixture::new(
        r##"
//- /index.toml
format = 1
[packages]
provider = ["ops"]
//- /ops/bundle.toml
format = 1
edition = "2024"
[applies]
package = "provider"
source = "crates-io"
version = ">=1"
[[macros]]
kind = "derive"
export = "Read"
rules = "ops.rge"
[[macros]]
kind = "derive"
export = "Write"
features = ["write"]
rules = "ops.rge"
//- /ops/ops.rge
macro_rules! {
    exports $Trait($op) { Read(read), Write(write) }
    derive() ($s:struct_or_enum) => {
        ${when any s.options($op, (enabled)) {
            impl $Trait for ${s.ty} { fn $op($op: u8) {} }
        }}
    };
}
//- /ops/test_cases.toml
version = "1.0.0"
editor_only_reason = "Test provider"
[[case]]
export = "Read"
input = "#[read(enabled)] struct A;"
contains = ["implReadforA{fnread(read:u8)"]
[[case]]
export = "Write"
features = ["write"]
input = "#[write(enabled)] struct B;"
contains = ["implWriteforB{fnwrite(write:u8)"]
"##,
    )
    .with_sources(&[], &[""]);
    let root = fixture.path("");
    assert_eq!(ProcExpanderRegistry::check(&root, &[]).unwrap(), 2);
    let registry = fixture.load([]);
    let selected = select(&registry, "provider", "1.0.0", "crates-io", &[]).unwrap();
    assert_eq!(export_names(&selected), ["Read"]);
    ProcExpander::compile(&selected[0].definition).unwrap();

    let source = fixture.read("ops/ops.rge");
    for (table, message) in [
        ("Read(read)", "missing export Write"),
        (
            "Read(read), Write(write), Copy(copy)",
            "no manifest entry uses Copy",
        ),
    ] {
        fixture.write(
            "ops/ops.rge",
            source.replace("Read(read), Write(write)", table),
        );
        let err = ProcExpanderRegistry::check(&root, &[]).unwrap_err();
        let error = format!("{err:#}");
        assert!(
            error.contains("ops.rge") && error.contains(message),
            "{error}"
        );
    }
}
