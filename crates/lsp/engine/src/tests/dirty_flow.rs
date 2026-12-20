use std::fmt::Write as _;

use expect_test::expect;
use gen_lsp_types::CompletionItemTextEdit;
use rg_lsp_proto::{CompletionClientCapabilities, QueryError};

use super::utils::{LspEngineFixture, LspQuery};

#[tokio::test]
async fn completion_shows_the_declaring_trait_and_compact_signature() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_completion_labels"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        struct Args;
        "#,
    )
    .await;
    let dirty = fixture
        .did_open_dirty(
            "src/lib.rs",
            1,
            r#"
struct Args;
trait Parser: Sized {
    fn parse() -> Self { loop {} }
    fn parse_from<I>(input: I) -> Self where I: Copy { loop {} }
    fn valid(&self) -> bool { true }
}
impl Parser for Args {}
impl Args { pub fn clear(&mut self) {} }
fn demo(mut args: Args) {
    let _ = Args::pars$path$;
    args.val$method$;
    args.cl$existing$();
}
"#,
        )
        .await;
    let capabilities = CompletionClientCapabilities {
        snippet_support: true,
        label_details_support: true,
        ..Default::default()
    };
    let mut rows = String::new();
    for (marker, labels) in [
        ("path", &["parse", "parse_from"][..]),
        ("method", &["valid"]),
        ("existing", &["clear"]),
    ] {
        let items = fixture
            .dirty_completion_items(&dirty, marker, capabilities)
            .await;
        for label in labels {
            let item = items.iter().find(|item| item.label == *label).unwrap();
            let details = item.label_details.as_ref().unwrap();
            let Some(CompletionItemTextEdit::TextEdit(edit)) = &item.text_edit else {
                panic!("missing edit for {label}");
            };
            writeln!(
                rows,
                "{label}{}  {}",
                details.detail.as_deref().unwrap_or_default(),
                details.description.as_deref().unwrap()
            )
            .unwrap();
            writeln!(rows, "  detail: {}", item.detail.as_deref().unwrap()).unwrap();
            writeln!(rows, "  insert: {}", edit.new_text).unwrap();
        }
    }
    expect![[r#"
        parse() (as Parser)  fn() -> Self
          detail: fn parse() -> Self
          insert: parse()$0
        parse_from(…) (as Parser)  fn(I) -> Self
          detail: fn parse_from<I>(input: I) -> Self where I: Copy
          insert: parse_from(${1:input})$0
        valid() (as Parser)  fn(&self) -> bool
          detail: fn valid(&self) -> bool
          insert: valid()$0
        clear  fn(&mut self)
          detail: pub fn clear(&mut self)
          insert: clear
    "#]]
    .assert_eq(&rows);

    let plain = fixture
        .dirty_completion_items(&dirty, "path", CompletionClientCapabilities::default())
        .await;
    let parse = plain.iter().find(|item| item.label == "parse").unwrap();
    assert!(parse.label_details.is_none());
    assert_eq!(parse.detail.as_deref(), Some("fn parse() -> Self"));
    fixture.shutdown().await;
}

#[tokio::test]
async fn resolves_named_and_extension_trait_completion_imports() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_completion_imports"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        mod consumer;
        mod sibling;
        pub mod collections {
            pub struct Widget;
        }
        pub use sibling::RenderExt as WidgetRenderer;

        //- /src/consumer.rs
        fn render_widget(value: u32) {
            let _: Wid$type$;
            value.render_wi$method$;
        }
        #[cfg(any())]
        use crate::collections::Widget;

        //- /src/sibling.rs
        pub trait RenderExt { fn render_widget(&self); }
        impl RenderExt for u32 { fn render_widget(&self) {} }
        "#,
    )
    .await;

    fixture.did_open_saved("src/consumer.rs", 1).await;
    let widget = fixture
        .check_auto_import("type", "Widget", "use crate::collections::Widget;")
        .await;
    let method = fixture
        .check_auto_import("method", "render_widget", "use crate::WidgetRenderer as _;")
        .await;

    for (item, declaration, description, import_hint) in [
        (
            &widget.item,
            "struct Widget",
            "struct Widget",
            " (use crate::collections::Widget)",
        ),
        (
            &method.item,
            "fn render_widget(&self)",
            "fn(&self)",
            "() (use crate::WidgetRenderer as _)",
        ),
    ] {
        let label_details = item.label_details.as_ref().expect("separate import hint");
        assert_eq!(item.detail.as_deref(), Some(declaration));
        assert_eq!(label_details.description.as_deref(), Some(description));
        assert_eq!(label_details.detail.as_deref(), Some(import_hint));
    }

    // The displayed return type changes, but the same method still needs the same import.
    fixture
        .did_change_full(
            "src/sibling.rs",
            2,
            "pub trait RenderExt { fn render_widget(&self) -> u32; }\n\
             impl RenderExt for u32 { fn render_widget(&self) -> u32 { *self } }\n",
        )
        .await;
    fixture
        .check_revalidated_auto_import(
            "src/consumer.rs",
            &widget,
            Some("use crate::collections::Widget;"),
        )
        .await;

    fixture.accept_completion("src/consumer.rs", 3, &method.item);
    fixture
        .check_revalidated_auto_import(
            "src/consumer.rs",
            &method,
            Some("use crate::WidgetRenderer as _;"),
        )
        .await;
    fixture.accept_completion("src/consumer.rs", 4, &widget.item);
    fixture
        .check_revalidated_auto_import(
            "src/consumer.rs",
            &widget,
            Some("use crate::collections::Widget;"),
        )
        .await;

    // The accepted name still follows the saved text, but now that text is inside a
    // different module. Resolving the old row must leave that module alone.
    fixture
        .did_change_full(
            "src/consumer.rs",
            5,
            "mod elsewhere {\nfn render_widget(value: u32) {\n    let _: Widget;\n}\n}\n",
        )
        .await;
    fixture
        .check_revalidated_auto_import("src/consumer.rs", &widget, None)
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn completes_applicable_extension_methods_across_crates() {
    // These names sort before the applicable methods and would otherwise fill the shortlist.
    let decoys = (0..17)
        .map(|i| {
            format!(
                "pub trait Decoy{i} {{ fn render_a{i}(&self) {{}} }}\n            impl Decoy{i} for bool {{}}"
            )
        })
        .collect::<Vec<_>>()
        .join("\n            ");
    let fixture = LspEngineFixture::initialized(&format!(
        r#"
        //- /Cargo.toml
        [workspace]
        members = ["app", "catalog"]
        resolver = "3"

        //- /catalog/Cargo.toml
        [package]
        name = "catalog"
        version = "0.1.0"
        edition = "2024"

        //- /catalog/src/lib.rs
        pub trait RemoteExt {{ fn render_remote(&self) {{}} }}
        impl RemoteExt for u32 {{}}
        pub trait CatalogExt {{ fn render_catalog(&self) {{}} }}
        impl CatalogExt for u32 {{}}
        pub trait BorrowedExt {{ fn borrowed(self); }}
        impl BorrowedExt for &u32 {{ fn borrowed(self) {{}} }}

        //- /app/Cargo.toml
        [package]
        name = "app"
        version = "0.1.0"
        edition = "2024"

        [dependencies]
        catalog = {{ path = "../catalog" }}

        //- /app/src/lib.rs
        mod consumer;
        mod decoys {{
            {decoys}
        }}
        mod render {{
            pub trait LocalExt {{ fn render_local(&self) {{}} }}
            impl<T> LocalExt for T {{}}
        }}
        pub use render::LocalExt as LocalRenderer;
        pub use catalog::RemoteExt as RemoteRenderer;

        //- /app/src/consumer.rs
        fn demo(value: &u32) {{
            value.render_$method$;
        }}
        fn borrowed(value: u32) {{
            value.bor$borrow$;
        }}
        "#,
    ))
    .await;

    fixture.did_open_saved("app/src/consumer.rs", 1).await;
    for (label, edit) in [
        ("render_local", "use crate::LocalRenderer as _;"),
        ("render_remote", "use crate::RemoteRenderer as _;"),
        ("render_catalog", "use catalog::CatalogExt as _;"),
    ] {
        fixture.check_auto_import("method", label, edit).await;
    }
    fixture
        .check_auto_import("borrow", "borrowed", "use catalog::BorrowedExt as _;")
        .await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn unsaved_global_declarations_support_semantic_queries() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_flow"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct SavedUser {
            pub saved_field: SavedName,
        }

        pub struct SavedName;

        pub fn demo(user: SavedUser) {
            let _ = user.saved_field;
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub struct DirtyUser {
    /// Field that exists only in the unsaved buffer.
    pub dirty_field: DirtyName,
}

pub struct DirtyName;

pub fn demo(user: DirtyUser) {
    let _completion = user.dirty_$complete$;
    let _hover = user.dirty_$hover$field;
}
"#,
        )
        .await;

    fixture
        .check_dirty_queries(
            &dirty,
            &[
                LspQuery::completion("complete dirty field", "complete"),
                LspQuery::hover("hover dirty field", "hover"),
                LspQuery::document_symbol("dirty document symbols", "src/lib.rs"),
            ],
            expect![[r#"
                // complete dirty field
                dirty_field Field
                  detail: pub dirty_field: DirtyName
                  edit: /src/lib.rs:9:27-9:33 -> dirty_field

                // hover dirty field
                range: /src/lib.rs:10:22-10:33
                markdown:
                  ```rust
                  lsp_dirty_flow::DirtyUser

                  pub dirty_field: DirtyName
                  ```

                  Field that exists only in the unsaved buffer.

                // dirty document symbols
                Struct DirtyUser 1:11-1:20
                  Field dirty_field 3:8-3:19
                Struct DirtyName 6:11-6:20
                Function demo 8:7-8:11
            "#]],
        )
        .await;

    fixture
        .check_workspace_symbols("DirtyUser", &["DirtyUser"])
        .await;
    fixture.did_save_dirty(&dirty).await;
    fixture
        .check_workspace_symbols("DirtyUser", &["DirtyUser"])
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_imports_and_item_headers_share_the_active_source() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_item_surface"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub mod api {
            pub struct Only;
        }

        pub struct Foo;

        pub struct Wrapper {
            pub value: Foo,
        }

        impl Foo {
            pub fn new() {
                let saved = true;
            }
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
use ap$root_import$;
use crate::api::On$qualified_import$;

pub mod api {
    pub struct Only;
}

pub struct Foo;

pub struct Wrapper {
    pub value: F$type$oo,
}

impl F$impl$oo {
    pub fn n$method$ew() {
        let current = true;
    }
}
"#,
        )
        .await;

    fixture
        .check_dirty_queries(
            &dirty,
            &[
                LspQuery::completion("complete newly typed import root", "root_import"),
                LspQuery::completion("complete newly typed qualified import", "qualified_import"),
                LspQuery::hover("hover moved impl type", "impl"),
                LspQuery::hover("hover method with a dirty body", "method"),
                LspQuery::goto_definition("define moved impl type", "impl"),
                LspQuery::goto_type_definition("type of moved field", "type"),
                LspQuery::document_highlight("highlight moved method", "method"),
                LspQuery::document_highlight("highlight moved field type", "type"),
            ],
            expect![[r#"
                // complete newly typed import root
                Foo Struct
                  detail: struct Foo
                  edit: /src/lib.rs:1:4-1:6 -> Foo
                Wrapper Struct
                  detail: struct Wrapper
                  edit: /src/lib.rs:1:4-1:6 -> Wrapper
                api Module
                  detail: mod api
                  edit: /src/lib.rs:1:4-1:6 -> api

                // complete newly typed qualified import
                Only Struct
                  detail: struct Only
                  edit: /src/lib.rs:2:16-2:18 -> Only

                // hover moved impl type
                range: /src/lib.rs:14:5-14:8
                markdown:
                  ```rust
                  lsp_dirty_item_surface::Foo

                  pub struct Foo
                  ```

                // hover method with a dirty body
                range: /src/lib.rs:15:11-15:14
                markdown:
                  ```rust
                  lsp_dirty_item_surface::Foo::new

                  pub fn new()
                  ```

                /src/lib.rs:8:11-8:14 // define moved impl type
                /src/lib.rs:8:11-8:14 // type of moved field
                read 15:11-15:14 // highlight moved method

                // highlight moved field type
                read 8:11-8:14
                read 11:15-11:18
                read 14:5-14:8
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_module_use_paths_resolve_in_the_active_module_scope() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_use_paths"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub mod api {
            pub mod nested {
                pub struct User;
                pub struct Account;
            }
        }

        pub mod exports {
            pub use crate::api::{nested::User, nested::Account as PublicAccount};
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
// An unrelated edit moves every saved import span.
pub mod api {
    pub mod nested {
        pub struct User;
        pub struct Account;
    }
}

pub mod exports {
    pub use crate::api::{nested::Us$0er, nested::Account as Public$1Account}; // hover("hover a moved re-export path"), goto("define a moved re-export alias")
}
"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // hover a moved re-export path
                range: /src/lib.rs:10:33-10:37
                markdown:
                  ```rust
                  lsp_dirty_use_paths::api::nested::User

                  pub struct User
                  ```

                /src/lib.rs:5:19-5:26 // define a moved re-export alias
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_header_type_definition_lowers_transparent_aliases() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_type_alias"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct Wrapper<T>(pub T);
        pub struct User;
        pub type Alias<T> = Wrapper<T>;

        pub fn inspect(_: Alias<User>) {}
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
// Move the unchanged signature away from every saved offset.
pub struct Wrapper<T>(pub T);
pub struct User;
pub type Alias<T> = Wrapper<T>;

pub fn inspect(_: Ali$0as<User>) {} // goto_type("type of an alias in a moved header")
"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // type of an alias in a moved header
                /src/lib.rs:2:11-2:18
                /src/lib.rs:3:11-3:15
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn completion_observes_unsaved_sibling_declarations() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_current_source_cross_file"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        mod consumer;

        pub struct SavedUser {
            pub saved_field: usize,
        }

        //- /src/consumer.rs
        use crate::SavedUser;

        pub fn inspect(user: SavedUser) {
            let _ = user.saved_field;
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    fixture.did_open_saved("src/consumer.rs", 1).await;
    fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
mod consumer;

pub struct SavedUser {
    pub saved_field: usize,
    /// Field that exists only in the unsaved sibling.
    pub editor_field: usize,
}
"#,
        )
        .await;
    let consumer = fixture
        .did_change_full(
            "src/consumer.rs",
            2,
            r#"
use crate::SavedUser;

pub fn inspect(user: SavedUser) {
    let _ = user.editor_$0; // complete("complete from edited sibling semantics")
    let _: Saved$0User = user; // goto("navigate to the edited declaration")
}
"#,
        )
        .await;

    fixture
        .check_dirty(
            &consumer,
            expect![[r#"
                // complete from edited sibling semantics
                editor_field Field
                  detail: pub editor_field: usize
                  edit: /src/consumer.rs:4:17-4:24 -> editor_field
                saved_field Field
                  detail: pub saved_field: usize
                  edit: /src/consumer.rs:4:17-4:24 -> saved_field

                /src/lib.rs:3:11-3:20 // navigate to the edited declaration
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn trait_call_definition_uses_the_edited_impl_destination() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_trait_call_definition"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        mod consumer;
        pub trait Named {
            fn name(&self);
        }
        pub struct User;
        pub struct Account;
        impl Named for User {
            fn name(&self) {}
        }
        impl Named for Account {
            fn name(&self) {}
        }

        //- /src/consumer.rs
        use crate::{Account, Named, User};

        pub fn inspect(user: User, account: Account) {
            let value = user;
            value.name();
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    fixture.did_open_saved("src/consumer.rs", 1).await;
    fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
// Move the implementation without changing its declaration.
// Its saved span must be mapped into this editor text.
mod consumer;
pub trait Named {
    fn name(&self);
}
pub struct User;
pub struct Account;
impl Named for User {
    fn name(&self) {}
}
impl Named for Account {
    fn name(&self) {}
}
"#,
        )
        .await;
    let consumer = fixture
        .did_change_full(
            "src/consumer.rs",
            2,
            r#"
use crate::{Account, Named, User};

pub fn inspect(user: User, account: Account) {
    let value = account;
    value.na$0me(); // goto("navigate using the current receiver and destination text")
}
"#,
        )
        .await;
    fixture
        .check_dirty(
            &consumer,
            expect![[r#"
                /src/lib.rs:13:7-13:11 // navigate using the current receiver and destination text
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn definition_uses_the_destination_documents_edited_locations() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_definition_destination"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        mod consumer;
        mod unrelated;

        pub struct SavedUser;

        //- /src/consumer.rs
        use crate::SavedUser;

        pub fn inspect(_: Saved$definition$User) {}

        //- /src/unrelated.rs
        pub struct Unrelated;
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    fixture.did_open_saved("src/consumer.rs", 1).await;
    fixture.did_open_saved("src/unrelated.rs", 1).await;
    fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
// Unsaved lines move the declaration away from its saved byte range.
// Navigation must use the captured destination instead.
mod consumer;
mod unrelated;

pub struct SavedUser;
"#,
        )
        .await;
    fixture
        .did_change_full("src/unrelated.rs", 2, "pub struct DifferentUnrelated;\n")
        .await;

    fixture
        .check_queries(
            &[LspQuery::goto_definition(
                "map a saved target into current destination text",
                "definition",
            )],
            expect![[r#"
                /src/lib.rs:6:11-6:20 // map a saved target into current destination text
            "#]],
        )
        .await;

    // Once the destination declaration itself changes, there is no structural proof for the
    // saved range. Omitting it is safer than navigating to whatever occupies the old coordinates.
    fixture
        .did_change_full(
            "src/lib.rs",
            3,
            r#"
mod consumer;
mod unrelated;

pub struct CurrentUser;
"#,
        )
        .await;
    fixture
        .check_queries(
            &[LspQuery::goto_definition(
                "omit an unprovable dirty destination",
                "definition",
            )],
            expect![[r#"
                none // omit an unprovable dirty destination
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn removed_declarations_do_not_resolve_through_saved_ranges() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_navigation_source_identity"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct SavedTarget;

        pub fn inspect() {
            let _: SavedTarget;
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub fn inspect() {
    let _: Saved$definition$Target = todo!();
}
"#,
        )
        .await;

    // The old declaration's numeric range overlaps the edited body. Removed declarations must
    // not participate in either navigation or highlights.
    fixture
        .check_dirty_queries(
            &dirty,
            &[
                LspQuery::goto_definition(
                    "omit a saved declaration removed from current text",
                    "definition",
                ),
                LspQuery::document_highlight(
                    "unresolved reference has no highlights",
                    "definition",
                ),
            ],
            expect![[r#"
                none // omit a saved declaration removed from current text
                none // unresolved reference has no highlights
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn completion_recovers_an_open_source_removed_on_disk() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_removed_open_source"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        mod entry;
        mod removed;
        pub use removed::User;

        //- /src/entry.rs
        use crate::User;

        pub fn inspect(user: User) {
            let _ = user.field;
        }

        //- /src/removed.rs
        pub struct User {
            pub field: usize,
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/removed.rs", 1).await;
    let entry = fixture
        .did_open_dirty(
            "src/entry.rs",
            1,
            r#"
use crate::User;

pub fn inspect(user: User) {
    let _ = user.fi$0; // complete("completion survives a removed open sibling")
}
"#,
        )
        .await;
    fixture.remove_file_without_notification("src/removed.rs");
    // Query the removed file to notice the disk race. After recovery, completion in
    // entry.rs needs the still-open editor contents of removed.rs to find User's field.
    fixture
        .check_completion_error("src/removed.rs", QueryError::SavedSourceChanged)
        .await;

    fixture
        .check_dirty(
            &entry,
            expect![[r#"
                // completion survives a removed open sibling
                field Field
                  detail: pub field: usize
                  edit: /src/entry.rs:4:17-4:19 -> field
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_completion_preserves_specialized_and_postfix_edit_ranges() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_specialized_completions"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub fn demo(local_capture: usize, condition: bool) {}
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub fn demo(local_capture: usize, condition: bool) {
    let _ = format!("{loc$0}"); // complete("complete dirty format capture")
    let _ = env!("CARGO_MAN$0"); // complete("complete dirty Cargo environment")
    let _ = condition.i$0; // complete("complete dirty boolean postfix")
}
"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // complete dirty format capture
                local_capture Variable
                  detail: format capture local_capture
                  edit: /src/lib.rs:2:22-2:25 -> local_capture

                // complete dirty Cargo environment
                CARGO_MANIFEST_DIR Value
                  detail: directory containing this package manifest
                  edit: /src/lib.rs:3:18-3:27 -> CARGO_MANIFEST_DIR
                CARGO_MANIFEST_PATH Value
                  detail: path to this package manifest
                  edit: /src/lib.rs:3:18-3:27 -> CARGO_MANIFEST_PATH

                // complete dirty boolean postfix
                if Snippet
                  detail: postfix if expr
                  edit: /src/lib.rs:4:12-4:23 -> "if condition {\n}"
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn completion_ranks_the_active_parameter_type_from_unsaved_source() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_completion_expected_type"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        fn send(_: u8) {}
        "#,
    )
    .await;
    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
fn send(_: bool) {}
fn demo(choice_a_number: u8, choice_z_flag: bool) {
    send($argument$
"#,
        )
        .await;
    let items = fixture
        .dirty_completion_items(&dirty, "argument", CompletionClientCapabilities::default())
        .await;
    let sort_text = |label| {
        items
            .iter()
            .find(|item| item.label == label)
            .and_then(|item| item.sort_text.as_deref())
            .expect("candidate has a protocol sort key")
    };
    assert!(sort_text("choice_z_flag") < sort_text("choice_a_number"));
    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_completion_uses_the_changed_incomplete_signature() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_signature_completion"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct Saved;
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub struct DirtyFixture;
pub struct Wrapper<T>(T);

pub fn demo<T, const N: usize>(value: Wrapper<Dirty$0 // complete("dirty incomplete signature completion")
"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // dirty incomplete signature completion
                T TypeParameter
                  detail: type parameter T
                  edit: /src/lib.rs:4:46-4:51 -> T
                N Constant
                  detail: const parameter N
                  edit: /src/lib.rs:4:46-4:51 -> N
                DirtyFixture Struct
                  detail: struct DirtyFixture
                  edit: /src/lib.rs:4:46-4:51 -> DirtyFixture
                Wrapper Struct
                  detail: struct Wrapper
                  edit: /src/lib.rs:4:46-4:51 -> Wrapper
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_moved_body_keeps_its_generic_scope() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_moved_body_completion"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub fn inspect<SessionGeneric: Default>() {
            let _: SessionGeneric = SessionGeneric::default();
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
use std::fmt::Debug;

pub fn inspect<SessionGeneric: Default>() {
    let _: SessionG$0 = SessionGeneric::default(); // complete("complete a generic from a moved saved owner")
}
"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // complete a generic from a moved saved owner
                SessionGeneric TypeParameter
                  detail: type parameter SessionGeneric
                  edit: /src/lib.rs:4:11-4:19 -> SessionGeneric
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_impl_completion_uses_its_edited_module_scope() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_impl_completion"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct SyntaxDocumentSymbolCollector;

        impl SyntaxDocumentSymbolCollector {}

        mod nested {
            pub struct NestedSaved;
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"pub struct Edited; impl Edi$0 // complete("dirty impl header completion")"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // dirty impl header completion
                Edited Struct
                  detail: struct Edited
                  edit: /src/lib.rs:0:24-0:27 -> Edited
            "#]],
        )
        .await;

    // The new inline module and its declarations are visible before saving too.
    let nested = fixture
        .did_change_full(
            "src/lib.rs",
            3,
            r#"mod nested {
    pub struct NestedEdited;
    impl Nes$0 // complete("dirty nested impl header completion")
}"#,
        )
        .await;
    fixture
        .check_dirty(
            &nested,
            expect![[r#"
                // dirty nested impl header completion
                NestedEdited Struct
                  detail: struct NestedEdited
                  edit: /src/lib.rs:2:9-2:12 -> NestedEdited
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn dirty_completion_handles_associated_paths_at_incomplete_file_end() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_associated_completion"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct Widget<T>(T);

        impl<T: Default> Widget<T> {
            pub fn new() -> Self {
                Self(T::default())
            }
        }

        pub fn edit_in_place() {}

        pub fn unfinished_at_eof() {}
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub struct Widget<T>(T);

impl<T: Default> Widget<T> {
    pub fn new() -> Self {
        Self(T::default())
    }
}

pub fn edit_in_place() {
    let _ = Widget::<u8>::ne$0(); // complete("dirty associated edit-in-place")
}

pub fn unfinished_at_eof() {
    let _ = Widget::<u8>::ne$0 // complete("dirty associated path at EOF")
"#,
        )
        .await;

    fixture
        .check_dirty(
            &dirty,
            expect![[r#"
                // dirty associated edit-in-place
                new Function
                  detail: pub fn new() -> Self
                  edit: /src/lib.rs:10:26-10:28 -> new

                // dirty associated path at EOF
                new Function
                  detail: pub fn new() -> Self
                  edit: /src/lib.rs:14:26-14:28 -> new
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

/// Exercise syntax that exists only in the editor buffer at the moments users commonly pause.
///
/// Forward-typing changes end at the completion cursor; edit-in-place changes retain their call or
/// pattern delimiters. Together they prevent the protocol path from relying on absent punctuation
/// or producing text that duplicates syntax the user already wrote.
#[tokio::test]
async fn dirty_completion_handles_realistic_incomplete_typing_states() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_dirty_completion_typed_states"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct Widget<T>(pub T);

        impl<T: Default> Widget<T> {
            pub fn new() -> Self {
                Self(T::default())
            }
        }

        pub struct Record {
            pub record_field: u8,
        }

        pub enum Event {
            Start,
            Data(u8),
            Stop { code: u8 },
        }

        pub trait Service {
            fn required(&self);
        }

        pub struct Worker;

        #[macro_export]
        macro_rules! local_macro {
            () => { 1u8 };
        }

        pub mod typed;

        //- /src/typed.rs
        impl crate::Service for crate::Worker {}

        pub fn macro_run() {}
        pub fn pattern_run(event: crate::Event) {}
        pub fn associated_run() {}
        pub fn record_run() {}
        pub fn format_run(local_capture: usize) {}

        //- /src/typed/parser.rs
        pub struct Parser;
        "#,
    )
    .await;

    fixture.did_open_saved("src/typed.rs", 1).await;

    let macro_edit = fixture
        .did_change_full(
            "src/typed.rs",
            2,
            r#"
pub fn macro_run() {
    let _ = crate::local_m$0!(); // complete("dirty macro edit keeps existing invocation")
}
"#,
        )
        .await;
    fixture
        .check_dirty(
            &macro_edit,
            expect![[r#"
                // dirty macro edit keeps existing invocation
                Event Enum
                  detail: enum Event
                  edit: /src/typed.rs:2:19-2:26 -> Event
                Record Struct
                  detail: struct Record
                  edit: /src/typed.rs:2:19-2:26 -> Record
                Service Interface
                  detail: trait Service
                  edit: /src/typed.rs:2:19-2:26 -> Service
                Widget Struct
                  detail: struct Widget
                  edit: /src/typed.rs:2:19-2:26 -> Widget
                Worker Struct
                  detail: struct Worker
                  edit: /src/typed.rs:2:19-2:26 -> Worker
                local_macro Function
                  detail: macro local_macro
                  edit: /src/typed.rs:2:19-2:26 -> local_macro
                typed Module
                  detail: mod typed
                  edit: /src/typed.rs:2:19-2:26 -> typed
            "#]],
        )
        .await;

    let pattern_edits = fixture
        .did_change_full(
            "src/typed.rs",
            3,
            r#"
pub fn pattern_run(event: crate::Event) {
    let crate::Event::Dat$0(_) = event; // complete("dirty tuple pattern keeps existing delimiters")
    let crate::Event::Sto$0 { code: _ } = event; // complete("dirty record pattern keeps existing delimiters")
}
"#,
        )
        .await;
    fixture
        .check_dirty(
            &pattern_edits,
            expect![[r#"
                // dirty tuple pattern keeps existing delimiters
                Data EnumMember
                  detail: variant Data
                  edit: /src/typed.rs:2:22-2:25 -> Data

                // dirty record pattern keeps existing delimiters
                Stop EnumMember
                  detail: variant Stop
                  edit: /src/typed.rs:3:22-3:25 -> Stop
            "#]],
        )
        .await;

    let associated = fixture
        .did_change_full(
            "src/typed.rs",
            4,
            r#"
pub fn associated_run() {
    let _ = crate::Widget::<u8>::$0 // complete("dirty empty associated path at EOF")
"#,
        )
        .await;
    fixture
        .check_dirty(
            &associated,
            expect![[r#"
                // dirty empty associated path at EOF
                new Function
                  detail: pub fn new() -> Self
                  edit: /src/typed.rs:2:33-2:33 -> new
            "#]],
        )
        .await;

    let record = fixture
        .did_change_full(
            "src/typed.rs",
            5,
            r#"
pub fn record_run() {
    let _ = crate::Record { $0 // complete("dirty empty record field at EOF")
"#,
        )
        .await;
    fixture
        .check_dirty(
            &record,
            expect![[r#"
                // dirty empty record field at EOF
                record_field Field
                  detail: pub record_field: u8
                  edit: /src/typed.rs:2:28-2:28 -> record_field
            "#]],
        )
        .await;

    let trait_impl = fixture
        .did_change_full(
            "src/typed.rs",
            6,
            r#"
impl crate::Service for crate::Worker {
    $0 // complete("dirty empty trait impl at EOF")
"#,
        )
        .await;
    fixture
        .check_dirty(
            &trait_impl,
            expect![[r#"
                // dirty empty trait impl at EOF
                unsafe Keyword
                  detail: keyword unsafe
                  edit: /src/typed.rs:2:4-2:4 -> unsafe
                async Keyword
                  detail: keyword async
                  edit: /src/typed.rs:2:4-2:4 -> async
                extern Keyword
                  detail: keyword extern
                  edit: /src/typed.rs:2:4-2:4 -> extern
                fn Keyword
                  detail: keyword fn
                  edit: /src/typed.rs:2:4-2:4 -> fn
                const Keyword
                  detail: keyword const
                  edit: /src/typed.rs:2:4-2:4 -> const
                type Keyword
                  detail: keyword type
                  edit: /src/typed.rs:2:4-2:4 -> type
                required Function
                  detail: required trait member: fn required(&self)
                  edit: /src/typed.rs:2:4-2:4 -> "fn required(&self) {\n    todo!()\n}"
            "#]],
        )
        .await;

    let format_capture = fixture
        .did_change_full(
            "src/typed.rs",
            7,
            r#"
pub fn format_run(local_capture: usize) {
    let _ = format!("{$format_capture$
"#,
        )
        .await;
    fixture
        .check_dirty_queries(
            &format_capture,
            &[LspQuery::completion(
                "dirty empty format capture at EOF",
                "format_capture",
            )],
            expect![[r#"
                // dirty empty format capture at EOF
                local_capture Variable
                  detail: format capture local_capture
                  edit: /src/typed.rs:2:22-2:22 -> local_capture
            "#]],
        )
        .await;

    let module = fixture
        .did_change_full(
            "src/typed.rs",
            8,
            r#"
mod $0 // complete("dirty empty module declaration at EOF")
"#,
        )
        .await;
    fixture
        .check_dirty(
            &module,
            expect![[r#"
                // dirty empty module declaration at EOF
                parser Module
                  detail: mod parser
                  edit: /src/typed.rs:1:4-1:4 -> parser
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn restored_unsaved_open_uses_its_edited_declarations() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_restored_dirty_flow"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct Saved;
        "#,
    )
    .await;

    let dirty = fixture
        .did_open_dirty(
            "src/lib.rs",
            1,
            r#"
pub struct Restored {
    /// Field that exists only in the restored editor buffer.
    pub restored_field: RestoredName,
}

pub struct RestoredName;

pub fn demo(value: Restored) {
    let _hover = value.restored_$hover$field;
}
"#,
        )
        .await;

    fixture
        .check_dirty_queries(
            &dirty,
            &[
                LspQuery::hover("hover restored field", "hover"),
                LspQuery::document_symbol("restored document symbols", "src/lib.rs"),
            ],
            expect![[r#"
                // hover restored field
                range: /src/lib.rs:9:23-9:37
                markdown:
                  ```rust
                  lsp_restored_dirty_flow::Restored

                  pub restored_field: RestoredName
                  ```

                  Field that exists only in the restored editor buffer.

                // restored document symbols
                Struct Restored 1:11-1:19
                  Field restored_field 3:8-3:22
                Struct RestoredName 6:11-6:23
                Function demo 8:7-8:11
            "#]],
        )
        .await;

    fixture.shutdown().await;
}
