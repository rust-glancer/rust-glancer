use gen_lsp_types::Position;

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
        demo = []

        [[example]]
        name = "demo"
        required-features = ["demo"]

        //- /app/src/lib.rs
        mod other;

        //- /app/src/other.rs
        fn helper() {}

        //- /app/examples/demo.rs
        #[cfg(not(test))] fn main() {}

        //- /app/tests/api.rs
        #[test] fn works() {}
    "#,
        config,
    )
    .await;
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
    assert!(example[0].args.executable_args.is_empty());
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
