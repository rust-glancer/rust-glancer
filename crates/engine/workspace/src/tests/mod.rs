mod utils;

use std::{collections::BTreeSet, ffi::OsStr, fs, process::Command};

use expect_test::expect;
use rg_cfg_eval::CfgOptions;
use test_fixture::{CrateFixture, fixture_crate};

use crate::{
    CargoMetadataConfig, CargoMetadataTarget, LoadedCargoMetadata, RustcTarget, SysrootCrate,
    SysrootSources, TargetKind, WorkspaceLoweringConfig, WorkspaceMetadata,
};

#[test]
fn dumps_normalized_workspace_metadata() {
    utils::check_workspace_metadata(
        r#"
//- /Cargo.toml
[workspace]
members = ["crates/app", "crates/dep"]
resolver = "3"

//- /crates/app/Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
dep_alias = { path = "../dep", package = "dep" }

[build-dependencies]
build_support = { path = "../../vendor/build_helper", package = "build_helper" }

[dev-dependencies]
dev_support = { path = "../../vendor/dev_helper", package = "dev_helper" }

[[example]]
name = "demo"
path = "examples/demo.rs"

[[test]]
name = "smoke"
path = "tests/smoke.rs"

[[bench]]
name = "api"
path = "benches/api.rs"

//- /crates/app/build.rs
fn main() {}

//- /crates/app/src/lib.rs
pub fn work() {}

//- /crates/app/src/main.rs
fn main() {}

//- /crates/app/examples/demo.rs
fn main() {}

//- /crates/app/tests/smoke.rs
#[test]
fn smoke() {}

//- /crates/app/benches/api.rs
fn main() {}

//- /crates/dep/Cargo.toml
[package]
name = "dep"
version = "0.1.0"
edition = "2024"

[dependencies]
helper_tools = { path = "../../vendor/helper", package = "helper" }

//- /crates/dep/src/lib.rs
pub fn dep() {}

//- /vendor/helper/Cargo.toml
[package]
name = "helper"
version = "0.1.0"
edition = "2024"

//- /vendor/helper/src/lib.rs
pub fn helper() {}

//- /vendor/build_helper/Cargo.toml
[package]
name = "build_helper"
version = "0.1.0"
edition = "2024"

//- /vendor/build_helper/src/lib.rs
pub fn build_helper() {}

//- /vendor/dev_helper/Cargo.toml
[package]
name = "dev_helper"
version = "0.1.0"
edition = "2024"

//- /vendor/dev_helper/src/lib.rs
pub fn dev_helper() {}
"#,
        expect![[r#"
            workspace .

            package app [member]
            manifest crates/app/Cargo.toml
            edition 2024
            targets
            - app [lib] crates/app/src/lib.rs
            - app [bin] crates/app/src/main.rs
            - demo [example] crates/app/examples/demo.rs
            - smoke [test] crates/app/tests/smoke.rs
            - api [bench] crates/app/benches/api.rs
            - build-script-build [custom-build] crates/app/build.rs
            dependencies
            - build_support -> build_helper [build]
            - dep_alias -> dep
            - dev_support -> dev_helper [dev]

            package build_helper [member]
            manifest vendor/build_helper/Cargo.toml
            edition 2024
            targets
            - build_helper [lib] vendor/build_helper/src/lib.rs
            dependencies
            - <none>

            package dep [member]
            manifest crates/dep/Cargo.toml
            edition 2024
            targets
            - dep [lib] crates/dep/src/lib.rs
            dependencies
            - helper_tools -> helper

            package dev_helper [member]
            manifest vendor/dev_helper/Cargo.toml
            edition 2024
            targets
            - dev_helper [lib] vendor/dev_helper/src/lib.rs
            dependencies
            - <none>

            package helper [member]
            manifest vendor/helper/Cargo.toml
            edition 2024
            targets
            - helper [lib] vendor/helper/src/lib.rs
            dependencies
            - <none>
        "#]],
    );
}

#[test]
fn normalizes_missing_target_sources_by_workspace_membership() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
dep = { path = "dep" }

[[example]]
name = "app-demo"
path = "examples/app-demo.rs"

//- /src/lib.rs
pub struct App;

//- /examples/app-demo.rs
fn main() {}

//- /dep/Cargo.toml
[package]
name = "dep"
version = "0.1.0"
edition = "2024"

[[example]]
name = "dep-demo"
path = "examples/dep-demo.rs"

//- /dep/src/lib.rs
pub struct Dep;

//- /dep/examples/dep-demo.rs
fn main() {}
"#,
    );
    let metadata = fixture.metadata();
    for path in ["examples/app-demo.rs", "dep/examples/dep-demo.rs"] {
        fs::remove_file(fixture.path(path))
            .expect("fixture example file should be removable after metadata is loaded");
    }

    let workspace = WorkspaceMetadata::for_tests(metadata, WorkspaceLoweringConfig::default())
        .expect("missing target sources should normalize by package membership");
    let app = workspace
        .workspace_packages()
        .find(|package| package.name == "app")
        .expect("fixture app package should be present");
    let app_root = fixture
        .path("Cargo.toml")
        .canonicalize()
        .expect("fixture manifest should canonicalize")
        .parent()
        .expect("fixture manifest should have a parent")
        .to_path_buf();

    assert!(
        app.targets.iter().any(|target| {
            target.kind == TargetKind::Example
                && target.src_path == app_root.join("examples/app-demo.rs")
        }),
        "workspace example paths should remain rooted at the canonical package directory"
    );
    let dep = workspace
        .packages()
        .iter()
        .find(|package| package.name == "dep")
        .expect("dependency package should be present");

    assert!(
        dep.targets
            .iter()
            .any(|target| target.kind == TargetKind::Lib),
        "dependency library target should remain available"
    );
    assert!(
        !dep.targets
            .iter()
            .any(|target| target.kind == TargetKind::Example),
        "missing dependency example target should be omitted"
    );
}

#[test]
fn injects_sysroot_packages_as_normalized_dependencies() {
    utils::check_workspace_metadata_with_sysroot(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

//- /src/lib.rs
pub struct App;

//- /sysroot/library/core/src/lib.rs
pub mod marker {
    pub struct Core;
}

//- /sysroot/library/alloc/src/lib.rs
pub mod marker {
    pub struct Alloc;
}

//- /sysroot/library/std/src/lib.rs
pub mod marker {
    pub struct Std;
}

//- /sysroot/library/proc_macro/src/lib.rs
pub struct TokenStream;
"#,
        expect![[r#"
            workspace .

            package alloc [sysroot]
            manifest sysroot/library/alloc/Cargo.toml
            edition 2024
            targets
            - alloc [lib] sysroot/library/alloc/src/lib.rs
            dependencies
            - core -> core

            package app [member]
            manifest Cargo.toml
            edition 2024
            targets
            - app [lib] src/lib.rs
            dependencies
            - alloc -> alloc [normal, build, dev]
            - core -> core [normal, build, dev]
            - std -> std [normal, build, dev]

            package core [sysroot]
            manifest sysroot/library/core/Cargo.toml
            edition 2024
            targets
            - core [lib] sysroot/library/core/src/lib.rs
            dependencies
            - <none>

            package proc_macro [sysroot]
            manifest sysroot/library/proc_macro/Cargo.toml
            edition 2024
            targets
            - proc_macro [lib] sysroot/library/proc_macro/src/lib.rs
            dependencies
            - alloc -> alloc
            - core -> core
            - std -> std

            package std [sysroot]
            manifest sysroot/library/std/Cargo.toml
            edition 2024
            targets
            - std [lib] sysroot/library/std/src/lib.rs
            dependencies
            - alloc -> alloc
            - core -> core
        "#]],
    );
}

#[test]
fn explicit_sysroot_root_requires_every_modeled_crate() {
    let incomplete = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"

//- /sysroot/library/core/src/lib.rs
pub struct Core;
//- /sysroot/library/alloc/src/lib.rs
pub struct Alloc;
//- /sysroot/library/std/src/lib.rs
pub struct Std;
"#,
    );
    assert!(
        SysrootSources::from_library_root(incomplete.path("sysroot/library")).is_none(),
        "a source tree without proc_macro should be rejected",
    );

    let complete = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"

//- /sysroot/library/core/src/lib.rs
pub struct Core;
//- /sysroot/library/alloc/src/lib.rs
pub struct Alloc;
//- /sysroot/library/std/src/lib.rs
pub struct Std;
//- /sysroot/library/proc_macro/src/lib.rs
pub struct TokenStream;
"#,
    );
    assert!(
        SysrootSources::from_library_root(complete.path("sysroot/library")).is_some(),
        "all modeled crate roots should form a usable sysroot",
    );
}

#[test]
fn sysroot_discovery_prefers_valid_rust_src_path_and_falls_back_to_rustc() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"

//- /override/library/core/src/lib.rs
pub struct Core;
//- /override/library/alloc/src/lib.rs
pub struct Alloc;
//- /override/library/std/src/lib.rs
pub struct Std;
//- /override/library/proc_macro/src/lib.rs
pub struct TokenStream;

//- /incomplete/library/core/src/lib.rs
pub struct Core;
//- /incomplete/library/alloc/src/lib.rs
pub struct Alloc;
//- /incomplete/library/std/src/lib.rs
pub struct Std;

//- /rustc-sysroot/lib/rustlib/src/rust/library/core/src/lib.rs
pub struct Core;
//- /rustc-sysroot/lib/rustlib/src/rust/library/alloc/src/lib.rs
pub struct Alloc;
//- /rustc-sysroot/lib/rustlib/src/rust/library/std/src/lib.rs
pub struct Std;
//- /rustc-sysroot/lib/rustlib/src/rust/library/proc_macro/src/lib.rs
pub struct TokenStream;
"#,
    );

    let override_root = fixture.path("override/library");
    let incomplete_root = fixture.path("incomplete/library");
    let missing_root = fixture.path("missing/library");
    let rustc_sysroot = fixture.path("rustc-sysroot");
    let expected_override = SysrootSources::from_library_root(&override_root).unwrap();
    let expected_fallback =
        SysrootSources::from_library_root(rustc_sysroot.join("lib/rustlib/src/rust/library"))
            .unwrap();

    let no_install = || panic!("available sources should not trigger rustup");

    // A complete `RUST_SRC_PATH` override wins without invoking the `rustc` fallback.
    let discovered = SysrootSources::discover_with(
        Some(override_root.as_os_str()),
        || panic!("valid RUST_SRC_PATH should take priority over rustc fallback"),
        no_install,
    );
    assert_eq!(discovered, Some(expected_override));

    // Empty, missing, or incomplete overrides fall back to `rustc --print sysroot`.
    for invalid_override in [
        None,
        Some(OsStr::new("")),
        Some(missing_root.as_os_str()),
        Some(incomplete_root.as_os_str()),
    ] {
        let discovered = SysrootSources::discover_with(
            invalid_override,
            || Some(rustc_sysroot.clone()),
            no_install,
        );
        assert_eq!(
            discovered,
            Some(expected_fallback.clone()),
            "override {invalid_override:?} should fall back to rustc sysroot",
        );
    }
}

#[test]
fn sysroot_discovery_rechecks_the_selected_toolchain_after_installing_rust_src() {
    let fixture = CrateFixture::from_files([]).with_fake_sysroot();
    let sysroot = fixture.path("toolchain");
    let library = sysroot.join("lib/rustlib/src/rust/library");
    let rustc = || Some(sysroot.clone());

    let sources = SysrootSources::discover_with(None, rustc, || {
        fs::create_dir_all(library.parent().unwrap()).unwrap();
        fs::rename(fixture.path("sysroot/library"), &library).unwrap();
        true
    });
    assert_eq!(
        sources.unwrap().library_root(),
        library.canonicalize().unwrap()
    );
}

#[test]
fn sysroot_discovery_can_continue_without_rust_src() {
    let fixture = CrateFixture::from_files([]);
    let no_toolchain = SysrootSources::discover_with(
        None,
        || None,
        || panic!("cannot install rust-src without a known sysroot"),
    );
    assert_eq!(no_toolchain, None);

    // Even a successful rustup command may leave this compiler without sources.
    for success in [false, true] {
        let sources =
            SysrootSources::discover_with(None, || Some(fixture.path("toolchain")), || success);
        assert_eq!(sources, None, "rustup success = {success}");
    }
}

#[test]
fn sysroot_cfg_options_do_not_inherit_package_features() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[features]
default = ["extra"]
extra = []

//- /src/lib.rs
pub struct App;

//- /sysroot/library/core/src/lib.rs
pub mod marker {
    pub struct Core;
}

//- /sysroot/library/alloc/src/lib.rs
pub mod marker {
    pub struct Alloc;
}

//- /sysroot/library/std/src/lib.rs
pub mod marker {
    pub struct Std;
}

//- /sysroot/library/proc_macro/src/lib.rs
pub struct TokenStream;
"#,
    );
    let sysroot = SysrootSources::from_library_root(fixture.path("sysroot/library"))
        .expect("fixture sysroot should be complete");
    let workspace =
        WorkspaceMetadata::for_tests(fixture.metadata(), WorkspaceLoweringConfig::default())
            .expect("fixture workspace metadata should build")
            .with_sysroot_sources(Some(sysroot));
    let app = workspace
        .packages()
        .iter()
        .find(|package| package.name == "app")
        .expect("fixture app package should exist");

    assert!(
        app.cfg_options.contains_key_value("feature", "extra"),
        "fixture should exercise package-local feature cfgs",
    );

    for name in ["core", "alloc", "std", "proc_macro"] {
        let package = workspace
            .packages()
            .iter()
            .find(|package| package.name == name)
            .unwrap_or_else(|| panic!("fixture sysroot package `{name}` should exist"));
        assert!(
            !package
                .cfg_options
                .key_values()
                .iter()
                .any(|value| value.key() == "feature"),
            "sysroot package `{name}` should use target cfg without package features",
        );
    }
}

#[test]
fn sysroot_atomic_cfgs_follow_the_target_widths() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"
//- /src/lib.rs
pub struct App;
"#,
    )
    .with_fake_sysroot();
    let metadata = fixture.metadata();
    let sysroot = SysrootSources::from_library_root(fixture.path("sysroot/library")).unwrap();

    // On targets like thumbv6m, rustc can report aligned atomic types but no compare-and-swap.
    let cases = [
        ("", &[][..], &[][..]),
        (r#"target_has_atomic_load_store="8""#, &[], &["8"]),
        (
            r#"target_has_atomic_primitive_alignment="ptr""#,
            &[],
            &["ptr"],
        ),
        (
            r#"target_has_atomic="32"
target_has_atomic="ptr"
target_has_atomic_load_store="8""#,
            &["32", "ptr"],
            &["8", "32", "ptr"],
        ),
    ];
    for (reported, compare_exchange, load_store) in cases {
        let target_cfg = CfgOptions::from_rustc_cfg_output(reported);
        let workspace = WorkspaceMetadata::lower(
            LoadedCargoMetadata {
                metadata: metadata.clone(),
                target_cfg: target_cfg.clone(),
                configured_lockfile: None,
            },
            WorkspaceLoweringConfig::default(),
        )
        .unwrap()
        .with_sysroot_sources(Some(sysroot.clone()));

        let app = workspace.workspace_packages().next().unwrap();
        assert_eq!(app.cfg_options, target_cfg);
        let core = workspace.sysroot_package(SysrootCrate::Core).unwrap();
        for (key, widths) in [
            ("target_has_atomic", compare_exchange),
            ("target_has_atomic_load_store", load_store),
        ] {
            let actual = core
                .cfg_options
                .key_values()
                .iter()
                .filter(|cfg| cfg.key() == key)
                .map(|cfg| cfg.value())
                .collect::<BTreeSet<_>>();
            assert_eq!(
                actual,
                widths.iter().copied().collect(),
                "{key} for {reported:?}"
            );
            assert_eq!(
                core.cfg_options.contains_atom(key),
                !widths.is_empty(),
                "{key} for {reported:?}"
            );
        }
    }
}

#[test]
fn lowering_cfg_options_distinguishes_workspace_only_and_global_atoms() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
dep = { path = "vendor/dep" }

//- /src/lib.rs
pub struct App;

//- /vendor/dep/Cargo.toml
[package]
name = "dep"
version = "0.1.0"
edition = "2024"

//- /vendor/dep/src/lib.rs
pub struct Dep;
"#,
    );
    let workspace = WorkspaceMetadata::for_tests(
        fixture.metadata(),
        WorkspaceLoweringConfig::default()
            .cfg_test(true)
            .custom_cfg_atoms(["tokio_unstable"]),
    )
    .expect("fixture workspace metadata should build");
    let app = workspace
        .packages()
        .iter()
        .find(|package| package.name == "app")
        .expect("fixture app package should exist");
    let dep = workspace
        .packages()
        .iter()
        .find(|package| package.name == "dep")
        .expect("fixture dep package should exist");

    for (label, package, expected_test, expected_custom) in [
        ("workspace package", app, true, true),
        ("dependency package", dep, false, true),
    ] {
        assert_eq!(
            package.cfg_options.contains_atom("test"),
            expected_test,
            "{label}: cfg(test)"
        );
        assert_eq!(
            package.cfg_options.contains_atom("tokio_unstable"),
            expected_custom,
            "{label}: custom cfg"
        );
    }
}

#[test]
fn cargo_feature_modes_reach_lowered_package_cfg_options() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[features]
default = ["default_on"]
default_on = []
extra = []

//- /src/lib.rs
pub struct App;
"#,
    );
    let cases = [
        (
            "custom features are additive",
            CargoMetadataConfig::default().custom_features(["extra"]),
            true,
            true,
        ),
        (
            "no default features keeps explicit features",
            CargoMetadataConfig::default()
                .no_default_features(true)
                .custom_features(["extra"]),
            false,
            true,
        ),
        (
            "all features combines with other options",
            CargoMetadataConfig::default()
                .all_features(true)
                .no_default_features(true)
                .custom_features(["extra"]),
            true,
            true,
        ),
    ];

    for (label, config, default_on, extra) in cases {
        let cfg_options = package_cfg_options_for_config(&fixture, config, "app");
        assert_eq!(
            cfg_options.contains_key_value("feature", "default_on"),
            default_on,
            "{label}: default_on"
        );
        assert_eq!(
            cfg_options.contains_key_value("feature", "extra"),
            extra,
            "{label}: extra"
        );
    }
}

#[test]
fn target_requirements_enable_the_same_local_features_as_cargo() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[features]
demo = ["middle"]
middle = ["inner", "demo", "strong/extra", "weak?/extra", "dep:explicit", "regular/extra"]
inner = []
regular = []

[dependencies]
strong = { package = "renamed", path = "strong", optional = true }
weak = { path = "weak", optional = true }
explicit = { path = "explicit", optional = true }
regular = { path = "regular" }

[[example]]
name = "demo"
required-features = ["demo"]

//- /src/lib.rs
//- /examples/demo.rs
fn main() {}
//- /strong/Cargo.toml
[package]
name = "renamed"
version = "0.1.0"
[features]
extra = []
//- /strong/src/lib.rs
//- /weak/Cargo.toml
[package]
name = "weak"
version = "0.1.0"
[features]
extra = []
//- /weak/src/lib.rs
//- /explicit/Cargo.toml
[package]
name = "explicit"
version = "0.1.0"
//- /explicit/src/lib.rs
//- /regular/Cargo.toml
[package]
name = "regular"
version = "0.1.0"
[features]
extra = []
//- /regular/src/lib.rs
"#,
    );
    // Discover the example with the default features. Ask Cargo separately what
    // it enables when we pass the example's requirements on the command line.
    let workspace =
        WorkspaceMetadata::for_tests(fixture.metadata(), WorkspaceLoweringConfig::default())
            .unwrap();
    let app = workspace
        .packages()
        .iter()
        .find(|p| p.name == "app")
        .unwrap();
    let example = app
        .targets
        .iter()
        .find(|t| t.kind == TargetKind::Example)
        .unwrap();
    let cargo = package_cfg_options_for_config(
        &fixture,
        CargoMetadataConfig::default().custom_features(["demo"]),
        "app",
    );
    let features = |cfg: &CfgOptions| {
        cfg.key_values()
            .iter()
            .filter(|kv| kv.key() == "feature")
            .map(|kv| kv.value().to_owned())
            .collect::<BTreeSet<_>>()
    };
    let runnable = crate::CargoTarget::runnable_cfg(&app.cfg_options, &example.runnable_features);
    assert_eq!(features(&runnable), features(&cargo));
}

#[test]
fn cargo_metadata_preserves_the_workspace_lockfile_from_a_member() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[workspace]
members = ["app"]
resolver = "3"

//- /.cargo/config.toml
[build]
jobs = 1

//- /Cargo.lock
version = 4

[[package]]
name = "app"
version = "0.1.0"

//- /app/Cargo.toml
[package]
name = "app"
version = "0.2.0"
edition = "2024"

//- /app/src/lib.rs
pub struct App;
"#,
    );
    let manifest_dir = fixture.path("app");
    let lockfile = fixture.path("Cargo.lock");
    let before = fs::read(&lockfile).unwrap();

    let config = CargoMetadataConfig::default();
    let loaded = config
        .load_metadata_with_target_cfg(&manifest_dir, None)
        .unwrap();
    assert_eq!(
        loaded.metadata.workspace_packages()[0].version.to_string(),
        "0.2.0"
    );
    assert_eq!(fs::read(&lockfile).unwrap(), before);

    fs::write(&lockfile, "not a Cargo lockfile").unwrap();
    assert!(
        config
            .load_metadata_with_target_cfg(&manifest_dir, None)
            .is_err()
    );

    // Metadata can also resolve a project before its first lockfile is generated.
    fs::remove_file(&lockfile).unwrap();
    config
        .load_metadata_with_target_cfg(&manifest_dir, None)
        .unwrap();
    assert!(!lockfile.exists());
    assert!(!manifest_dir.join("Cargo.lock").exists());
}

#[test]
fn cargo_metadata_shares_the_project_directory_with_cargo_check() {
    let fixture = fixture_crate(
        r#"
//- /app/Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
dep = { path = "../dep" }

//- /app/.cargo/config.toml
[resolver]
lockfile-path = "resolution/Cargo.lock"

//- /app/src/lib.rs
pub use dep::Dep;

//- /dep/Cargo.toml
[package]
name = "dep"
version = "0.1.0"
edition = "2024"

//- /dep/src/lib.rs
pub struct Dep;
"#,
    );
    let project_dir = fixture
        .path("app")
        .canonicalize()
        .expect("fixture project directory should canonicalize");
    let check = Command::new(env!("CARGO"))
        .current_dir(&project_dir)
        .args(["check", "--offline"])
        .output()
        .expect("fixture cargo check should start");
    assert!(
        check.status.success(),
        "fixture cargo check failed: {}",
        String::from_utf8_lossy(&check.stderr)
    );
    let lockfile = project_dir.join("resolution/Cargo.lock");
    let before = fs::read(&lockfile).expect("cargo check should write the configured lockfile");
    let modified = fs::metadata(&lockfile)
        .and_then(|metadata| metadata.modified())
        .expect("the lockfile should have a modification time");
    let cargo_metadata = cargo_metadata::MetadataCommand::new()
        .current_dir(&project_dir)
        .exec()
        .expect("Cargo should load fixture metadata from the project directory");

    fixture.write_fixture_files(
        r#"
//- /dep/Cargo.toml
[package]
name = "dep"
version = "0.2.0"
edition = "2024"
"#,
    );
    let config = CargoMetadataConfig::default();
    let loaded = config
        .load_metadata_with_target_cfg(&project_dir, None)
        .expect("rust-glancer should load fixture metadata");

    assert_eq!(
        loaded.metadata.workspace_root,
        cargo_metadata.workspace_root
    );
    let dependency = loaded
        .metadata
        .packages
        .iter()
        .find(|package| package.name.as_str() == "dep")
        .unwrap();
    assert_eq!(dependency.version.to_string(), "0.2.0");
    assert_eq!(
        fs::read(&lockfile).expect("configured lockfile should still exist"),
        before,
        "metadata should resolve the updated dependency without rewriting the configured lockfile"
    );
    assert_eq!(
        fs::metadata(&lockfile)
            .and_then(|metadata| metadata.modified())
            .expect("the lockfile should still have a modification time"),
        modified,
        "metadata should preserve the configured lockfile's modification time"
    );
    assert!(
        !project_dir.join("Cargo.lock").exists(),
        "metadata should use the same project-local Cargo config as check"
    );

    // A bad lockfile should still cause Cargo to report an error.
    fs::write(&lockfile, "not a Cargo lockfile").unwrap();
    assert!(
        config
            .load_metadata_with_target_cfg(&project_dir, None)
            .is_err()
    );
}

#[test]
fn workspace_member_discovery_ignores_feature_selection() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

//- /src/lib.rs
pub struct App;
"#,
    );
    let manifests = CargoMetadataConfig::default()
        .custom_features(["missing"])
        .load_workspace_member_manifest_paths(fixture.path(""))
        .expect("member discovery should not depend on full analysis feature selection");

    assert_eq!(
        manifests,
        vec![
            fixture
                .path("Cargo.toml")
                .canonicalize()
                .expect("fixture manifest should canonicalize")
        ],
    );
}

#[test]
fn computes_transitive_reverse_dependency_closure() {
    let fixture = fixture_crate(
        r#"
//- /Cargo.toml
[workspace]
members = ["crates/dep", "crates/mid", "crates/app", "crates/independent"]
resolver = "3"

//- /crates/dep/Cargo.toml
[package]
name = "dep"
version = "0.1.0"
edition = "2024"

//- /crates/dep/src/lib.rs
pub struct Dep;

//- /crates/mid/Cargo.toml
[package]
name = "mid"
version = "0.1.0"
edition = "2024"

[dependencies]
dep = { path = "../dep" }

//- /crates/mid/src/lib.rs
pub struct Mid(dep::Dep);

//- /crates/app/Cargo.toml
[package]
name = "app"
version = "0.1.0"
edition = "2024"

[dependencies]
mid = { path = "../mid" }

//- /crates/app/src/lib.rs
pub struct App(mid::Mid);

//- /crates/independent/Cargo.toml
[package]
name = "independent"
version = "0.1.0"
edition = "2024"

//- /crates/independent/src/lib.rs
pub struct Independent;
"#,
    );
    let workspace =
        WorkspaceMetadata::for_tests(fixture.metadata(), WorkspaceLoweringConfig::default())
            .expect("fixture workspace metadata should build");
    let dep_id = workspace
        .packages()
        .iter()
        .find(|package| package.name == "dep")
        .expect("dep package should exist")
        .id
        .clone();
    let affected_names = workspace
        .reverse_dependency_closure(&[dep_id])
        .into_iter()
        .map(|slot| workspace.packages()[slot].name.clone())
        .collect::<BTreeSet<_>>();

    assert_eq!(
        affected_names,
        BTreeSet::from(["app".to_string(), "dep".to_string(), "mid".to_string()]),
        "reverse dependency closure should include transitive dependents only"
    );
}

#[test]
fn parses_rustc_host_target_from_verbose_version_output() {
    let output = r#"
rustc 1.94.1
binary: rustc
host: aarch64-apple-darwin
release: 1.94.1
"#;

    let target = RustcTarget::parse_host_from_verbose_output(output)
        .expect("verbose rustc output should contain a host triple");

    assert_eq!(target.as_str(), "aarch64-apple-darwin");
}

#[test]
fn normalizes_explicit_cargo_metadata_target() {
    let config = CargoMetadataConfig::default().target_triple("  x86_64-unknown-linux-gnu  ");

    let CargoMetadataTarget::Triple(target) = config.target() else {
        panic!("non-empty explicit target should configure a target triple");
    };
    assert_eq!(target.as_str(), "x86_64-unknown-linux-gnu");
}

fn package_cfg_options_for_config(
    fixture: &CrateFixture,
    config: CargoMetadataConfig,
    package_name: &str,
) -> CfgOptions {
    let loaded = config
        .load_metadata_with_target_cfg(fixture.path(""), None)
        .expect("fixture cargo metadata should load");
    let workspace = WorkspaceMetadata::lower(loaded, WorkspaceLoweringConfig::default())
        .expect("fixture workspace metadata should build");

    workspace
        .packages()
        .iter()
        .find(|package| package.name == package_name)
        .unwrap_or_else(|| panic!("fixture package `{package_name}` should exist"))
        .cfg_options
        .clone()
}
