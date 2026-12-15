use gen_lsp_types::{Command, Location, LocationLink, LspAny, Position, Range};
use rg_lsp_proto::HoverNavigation;

use super::utils::LspEngineFixture;

fn destination(command: &Command) -> &LspAny {
    let Some([argument]) = command.arguments.as_deref() else {
        panic!("expected one destination for {}", command.title);
    };
    argument
}

#[tokio::test]
async fn hover_actions_follow_a_reexport_to_the_unsaved_type_declaration() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        mod model;
        pub use model::Item as Record;
        fn demo(input: Record, count: u32) { let _ = (in$value$put, co$primitive$unt); }

        //- /src/model.rs
        pub struct Item;
        "#,
    )
    .await;
    fixture
        .did_open_dirty("src/model.rs", 1, "// moved\n/*🦀*/ pub struct Item;\n")
        .await;

    let plain = fixture.hover("value", HoverNavigation::Disabled).await;
    assert!(serde_json::json!(plain).get("actions").is_none());
    let primitive = fixture.hover("primitive", HoverNavigation::Location).await;
    assert!(serde_json::json!(primitive).get("actions").is_none());

    let named = fixture.hover("value", HoverNavigation::Location).await;
    assert_eq!(named.hover, plain.hover);
    let [group] = named.actions.as_slice() else {
        panic!("expected one navigation group")
    };
    assert_eq!(group.title, "Go to ");
    let [item] = group.commands.as_slice() else {
        panic!("expected one type")
    };
    assert_eq!(item.command, "rust-analyzer.gotoLocation");
    assert_eq!(item.title, "Item");
    assert_eq!(item.tooltip.as_deref(), Some("app::model::Item"));
    let location: Location = serde_json::from_value(destination(item).clone()).expect("location");
    assert!(location.uri.as_str().ends_with("/src/model.rs"));
    assert_eq!(
        location.range,
        Range::new(Position::new(1, 18), Position::new(1, 22))
    );

    let linked = fixture.hover("value", HoverNavigation::LocationLink).await;
    let argument = destination(&linked.actions[0].commands[0]);
    let link: LocationLink = serde_json::from_value(argument.clone()).expect("location link");
    assert_eq!(link.target_uri, location.uri);
    assert_eq!(link.target_selection_range, location.range);
    assert!(link.target_range.start < location.range.start);
    assert!(link.target_range.end >= location.range.end);
    assert!(link.origin_selection_range.is_none());
    fixture.shutdown().await;
}

#[tokio::test]
async fn hover_actions_sort_nested_types_and_keep_distinct_types_with_the_same_name() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        [dependencies]
        dep = { path = "dep" }

        //- /dep/Cargo.toml
        [package]
        name = "dep"
        version = "0.1.0"
        edition = "2024"

        //- /dep/src/lib.rs
        pub struct Item;

        //- /src/lib.rs
        struct Item;
        trait Wrapper<T> {}
        macro_rules! both { ($arg:expr) => { (&$arg, &$arg) }; }
        fn demo(input: &dyn Wrapper<(dep::Item, Item, dep::Item)>) {
            let _ = both!(in$nested$put);
        }
        "#,
    )
    .await;
    let hover = fixture.hover("nested", HoverNavigation::Location).await;
    let commands = &hover.actions[0].commands;
    let paths: Vec<_> = commands
        .iter()
        .map(|command| command.tooltip.as_deref().expect("Rust path"))
        .collect();
    assert_eq!(paths, ["app::Item", "app::Wrapper", "dep::Item"]);
    assert_eq!(commands[0].title, commands[2].title);
    let external = destination(&commands[2]);
    assert!(
        external["uri"]
            .as_str()
            .expect("destination URI")
            .ends_with("/dep/src/lib.rs")
    );
    fixture.shutdown().await;
}
