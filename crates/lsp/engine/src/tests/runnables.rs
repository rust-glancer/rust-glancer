use gen_lsp_types::Position;
use rg_lsp_proto::RunnableAction;

use super::utils::LspEngineFixture;

#[tokio::test]
async fn runnables_use_the_edited_module_tree_and_the_selected_cargo_target() {
    let mut config = LspEngineFixture::engine_config();
    config.analysis.cargo_metadata_config = config
        .analysis
        .cargo_metadata_config
        .no_default_features(true)
        .custom_features(["extra", "other_only"]);
    let fixture = LspEngineFixture::initialized_with_engine_config(
        r#"
        //- /Cargo.toml
        [workspace]
        members = ["app", "other"]
        resolver = "3"

        //- /other/Cargo.toml
        [package]
        name = "other"
        version = "0.1.0"
        edition = "2024"

        [features]
        other_only = []

        //- /other/src/lib.rs
        pub fn helper() {}

        //- /app/Cargo.toml
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        [features]
        extra = []
        demo = ["middle"]
        middle = ["inner"]
        inner = []

        [[example]]
        name = "demo"
        required-features = ["demo"]

        //- /app/src/lib.rs
        mod other;
        #[path = "../examples/cases/checks.rs"] mod checks;

        //- /app/src/other.rs
        fn helper() {}

        //- /app/examples/demo.rs
        #[cfg(not(test))] fn main() {}
        #[cfg(test)] #[path = "cases/checks.rs"] mod checks;

        //- /app/examples/cases/checks.rs
        #[cfg(feature = "inner")] #[cfg_attr(test, tokio::test)] async fn enabled() {}
        mod fallback { #[cfg(not(feature = "inner"))] #[test] fn disabled() {} }

        //- /app/tests/api.rs
        #[test] fn works() {}
    "#,
        config,
    )
    .await;
    // The library and the example share checks.rs. Only the example enables demo.
    let library = fixture.runnables("app/src/lib.rs", None).await;
    let example = fixture.runnables("app/examples/demo.rs", None).await;
    assert!(!library.iter().any(|entry| entry.label == "tests in checks"));
    assert!(example.iter().any(|entry| entry.label == "tests in checks"));

    fixture
        .did_open_dirty("app/src/lib.rs", 2, r#"#[path = "other.rs"] mod parser;"#)
        .await;
    fixture
        .did_open_dirty(
            "app/src/other.rs",
            3,
            r#"
        mod tests {
            #[tokio::test] #[ignore = "slow"] async fn empty() {}
            #[cfg(any())] #[test] fn inactive() {}
            #[test] fn r#move() {}
            fn main() {}
        }
    "#,
        )
        .await;

    let entries = fixture.runnables("app/src/other.rs", None).await;
    let labels = entries
        .iter()
        .map(|item| item.label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(
        labels,
        [
            "test parser::tests::empty",
            "test parser::tests::r#move",
            "tests in parser::tests",
            "all tests in lib app",
            "run example demo"
        ]
    );
    let test = &entries[0];
    assert_eq!(test.args.cwd, test.args.workspace_root.join("app"));
    assert_eq!(
        test.args.cargo_args,
        [
            "test",
            "--package",
            "app",
            "--lib",
            "--no-default-features",
            "--features",
            "extra"
        ]
    );
    assert_eq!(
        test.args.executable_args,
        [
            "parser::tests::empty",
            "--exact",
            "--ignored",
            "--nocapture"
        ]
    );
    assert_eq!(
        entries[2].args.executable_args,
        ["parser::tests::", "--nocapture"]
    );
    let all = &entries[3];
    assert_eq!(all.action, RunnableAction::AllTests);
    assert!(all.location.is_none());
    assert_eq!(all.args.cargo_args, test.args.cargo_args);
    assert_eq!(all.args.executable_args, ["--nocapture"]);

    let cursor = test.location.as_ref().unwrap().target_selection_range.start;
    let matches = fixture.runnables("app/src/other.rs", Some(cursor)).await;
    assert_eq!(
        matches
            .iter()
            .filter(|item| item.location.is_some())
            .count(),
        2
    );
    assert_eq!(matches[0].label, test.label);

    let example = fixture
        .runnables("app/examples/demo.rs", Some(Position::new(0, 4)))
        .await;
    assert_eq!(
        example[0].args.cargo_args,
        [
            "run",
            "--package",
            "app",
            "--example",
            "demo",
            "--no-default-features",
            "--features",
            "extra,demo"
        ]
    );
    assert!(example[0].location.is_some());
    assert_eq!(example[0].args.cwd, example[0].args.workspace_root);
    assert!(example[0].args.executable_args.is_empty());
    let checks = fixture
        .runnables("app/examples/cases/checks.rs", None)
        .await;
    assert!(checks.iter().any(|entry| entry.label == "tests in checks"));
    assert!(
        checks
            .iter()
            .any(|entry| entry.label == "test checks::enabled")
    );
    assert!(
        !checks
            .iter()
            .any(|entry| entry.label == "test checks::fallback::disabled")
    );
    let integration = fixture.runnables("app/tests/api.rs", None).await;
    assert_eq!(
        integration[0].args.cargo_args[..5],
        ["test", "--package", "app", "--test", "api"]
    );
    assert_eq!(
        integration[0].args.executable_args,
        ["works", "--exact", "--nocapture"]
    );
    fixture.shutdown().await;
}

#[tokio::test]
async fn test_module_actions_agree_on_the_declaration_and_the_file() {
    // Cargo test enables cfg(test) even when the editor excludes test-only code.
    let fixture = LspEngineFixture::initialized_with_cfg_test(
        r#"
        //- /Cargo.toml
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        #[cfg(test)]
        mod tests;
        mod empty;
        mod disabled;
        mod wrapper {
            mod only { #[test] fn works() {} }
            mod hidden { #![cfg(any())] #[test] fn hidden() {} }
        }

        //- /src/tests/mod.rs
        #[path = "alternate.rs"] mod parser;
        mod lexer;

        //- /src/tests/alternate.rs
        fn helper() {}

        //- /src/tests/lexer.rs
        #[test] fn token() {}

        //- /src/empty.rs
        #[cfg(any())] #[test] fn disabled() {}
        #[cfg_attr(test, cfg_attr(any(), test))] fn helper() {}

        //- /src/disabled.rs
        #![cfg_attr(test, cfg(any()))]
        #[test] fn excluded() {}
    "#,
        false,
    )
    .await;
    let file = "src/tests/alternate.rs";
    fixture
        .did_open_dirty(
            file,
            2,
            "#[cfg_attr(test, tokio::test)] async fn empty() {}",
        )
        .await;

    // A dirty child can turn its parent into a group of two test modules.
    let root = fixture.runnables("src/lib.rs", None).await;
    let labels: Vec<_> = root.iter().map(|entry| entry.label.as_str()).collect();
    assert_eq!(
        labels,
        [
            "tests in tests",
            "test wrapper::only::works",
            "tests in wrapper::only",
            "all tests in lib app"
        ]
    );

    let parent = fixture.runnables("src/tests/mod.rs", None).await;
    let child = fixture.runnables(file, None).await;
    let disabled = fixture.runnables("src/disabled.rs", None).await;
    assert!(disabled.iter().all(|entry| entry.location.is_none()));
    for (entries, path) in [(&parent, "tests"), (&child, "tests::parser")] {
        let label = format!("tests in {path}");
        let group = entries.iter().find(|entry| entry.label == label).unwrap();
        let location = group.location.as_ref().unwrap();
        assert_eq!(location.target_selection_range.start, Position::new(0, 0));
        assert_eq!(
            group.args.executable_args,
            [format!("{path}::"), "--nocapture".to_owned()]
        );
    }
    let declaration = &parent[0];
    assert_eq!(declaration.label, "tests in tests::parser");
    assert_eq!(
        declaration.args.executable_args,
        child[1].args.executable_args
    );
    assert_eq!(
        child[0].args.executable_args,
        ["tests::parser::empty", "--exact", "--nocapture"]
    );

    // Keep the same module membership while changing the test's name and location.
    fixture
        .did_change_full(
            file,
            3,
            "fn helper() {}\n#[cfg_attr(test, tokio::test)] async fn renamed() {}",
        )
        .await;
    let renamed = fixture.runnables(file, None).await;
    assert_eq!(renamed[0].label, "test tests::parser::renamed");
    let location = renamed[0].location.as_ref().unwrap();
    assert_eq!(location.target_selection_range.start.line, 1);

    // Removing the last test leaves only the lexer, so the parent group disappears.
    fixture.did_change_full(file, 4, "fn helper() {}").await;
    let root = fixture.runnables("src/lib.rs", None).await;
    assert!(!root.iter().any(|entry| entry.label == "tests in tests"));
    fixture.shutdown().await;
}
