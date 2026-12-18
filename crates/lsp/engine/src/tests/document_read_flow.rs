use expect_test::expect;

use super::utils::{LspEngineFixture, LspQuery};

#[tokio::test]
async fn hover_resolves_aliased_constructor_and_macro_generated_associated_const() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "associated_const_lookup"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub trait Check {}
        pub struct Layer<T>(T);
        impl Check for i32 {}
        impl<T: Check> Check for Layer<T> {}

        type Eight<T> = Layer<Layer<Layer<Layer<Layer<Layer<Layer<Layer<T>>>>>>>>;
        type Deep<T> = Eight<Eight<Eight<Eight<T>>>>;

        macro_rules! capacity {
            () => { pub const CAPACITY: usize = 4; };
        }
        macro_rules! unrelated {
            () => { pub fn unrelated(&self) {} };
        }

        pub struct Matrix<T, const N: usize>([T; N]);
        pub type Square<T, const N: usize> = Matrix<T, N>;
        impl<T, const N: usize> Square<T, N> {
            capacity!();
            pub fn make(value: [T; N]) -> Self { Matrix(value) }
        }
        // The macro makes this a possible const owner until its members have been expanded.
        impl<T, const N: usize> Matrix<T, N> where Deep<T>: Check {
            unrelated!();
        }

        pub fn inspect() {
            let ma$0trix = Square::<_, 2>::make([1i32, 2]); // hover("matrix constructor result")
            let _ = Matrix::<i32, 2>::CAPA$0CITY; // hover("macro-generated constant")
        }

        pub fn inspect_variant() {
            enum Choice<T> { Ready(T) }
            #[allow(non_snake_case)]
            impl<T> Choice<T> where Deep<T>: Check {
                fn Ready() -> Self { loop {} }
            }

            let ch$0oice = Choice::<_>::Ready(1i32); // hover("variant with a same-named function")
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    fixture
        .check(expect![[r#"
            // matrix constructor result
            range: /src/lib.rs:27:8-27:14
            markdown:
              ```rust
              let matrix: Matrix<i32, 2>
              ```

            // macro-generated constant
            range: /src/lib.rs:28:30-28:38
            markdown:
              ```rust
              associated_const_lookup::Matrix::CAPACITY

              pub const CAPACITY: usize = 4 ; // 4
              ```

            // variant with a same-named function
            range: /src/lib.rs:38:8-38:14
            markdown:
              ```rust
              let choice: Choice<i32>
              ```
        "#]])
        .await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn syntax_requests_preserve_lazy_member_capture() {
    for request in ["formatting", "folding", "outline"] {
        let fixture = LspEngineFixture::initialized(
            r#"
            //- /Cargo.toml
            [package]
            name = "syntax_requests"
            version = "0.1.0"
            edition = "2015"

            //- /src/lib.rs
            #[rustc_builtin_macro]
            macro_rules! include { ($($args:tt)*) => {}; }
            pub struct Value;
            impl Value { include!("methods.rs"); }
            pub fn demo() { Value::wa$method$nted(); }

            //- /src/methods.rs
            pub fn wanted() -> u8 { 1u8 }

            //- /scratch.rs
            fn scratch() {
                let value = 1;
            }
            "#,
        )
        .await;
        fixture.did_open_saved("scratch.rs", 1).await;
        match request {
            "formatting" => {
                fixture
                    .check_formatting(
                        "syntax request",
                        "scratch.rs",
                        expect![[r#"
                            no edits // syntax request
                        "#]],
                    )
                    .await;
            }
            "folding" => {
                fixture
                    .check_folding(
                        "syntax request",
                        "scratch.rs",
                        true,
                        expect![[r#"
                            code 0:*-2:* // syntax request
                        "#]],
                    )
                    .await;
            }
            "outline" => {
                fixture
                    .check_queries(
                        &[LspQuery::document_symbol("syntax request", "scratch.rs")],
                        expect![[r#"
                            Function scratch 0:3-0:10 // syntax request
                        "#]],
                    )
                    .await;
            }
            _ => unreachable!("request comes from the test vector"),
        }

        // The standalone file has no semantic owner. Looking up its edition must leave this
        // include's first observation to the hover request, which needs the new signature.
        fixture
            .write_file_without_notification("src/methods.rs", "pub fn wanted() -> u16 { 1u16 }\n");
        fixture
            .check_queries(
                &[LspQuery::hover("included method", "method")],
                expect![[r#"
                    // included method
                    range: /src/lib.rs:4:23-4:29
                    markdown:
                      ```rust
                      syntax_requests::Value::wanted

                      pub fn wanted() -> u16
                      ```
                "#]],
            )
            .await;
        fixture.shutdown().await;
    }
}

#[tokio::test]
async fn const_hover_uses_current_initializer_values() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_const_values"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub const CAPACITY: usize = 4;
        pub const ENABLED: bool = false;
        pub fn inspect() {}
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let current = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub const CAPA$module$CITY: usize = 2 * 8;
pub const ENA$preview$BLED: bool = true;
pub fn inspect() {
    struct Buffer;
    impl Buffer {
        pub const CAPACITY: usize = 1 << 5;
    }
    const LOCAL: usize = { 2 + 3 };
    const LABEL: &str = "a  b";
    let _ = LA$local_preview$BEL;
    let _ = LO$local$CAL;
    let _ = Buffer::CAPA$associated$CITY;
}
"#,
        )
        .await;

    fixture
        .check_dirty_queries(
            &current,
            &[
                LspQuery::hover("edited module const value", "module"),
                LspQuery::hover("new associated const value", "associated"),
                LspQuery::hover("new body-local const value", "local"),
                LspQuery::hover("edited const initializer preview", "preview"),
                LspQuery::hover("new body-local initializer preview", "local_preview"),
            ],
            expect![[r#"
                // edited module const value
                range: /src/lib.rs:1:10-1:18
                markdown:
                  ```rust
                  lsp_const_values::CAPACITY

                  pub const CAPACITY: usize = 2 * 8; // 16
                  ```

                // new associated const value
                range: /src/lib.rs:12:20-12:28
                markdown:
                  ```rust
                  pub const CAPACITY: usize = 1 << 5; // 32
                  ```

                // new body-local const value
                range: /src/lib.rs:11:12-11:17
                markdown:
                  ```rust
                  const LOCAL: usize = { 2 + 3 }; // 5
                  ```

                // edited const initializer preview
                range: /src/lib.rs:2:10-2:17
                markdown:
                  ```rust
                  lsp_const_values::ENABLED

                  pub const ENABLED: bool = true
                  ```

                // new body-local initializer preview
                range: /src/lib.rs:10:12-10:17
                markdown:
                  ```rust
                  const LABEL: &str = "a  b"
                  ```
            "#]],
        )
        .await;

    fixture.did_save_dirty(&current).await;
    fixture
        .check_dirty_queries(
            &current,
            &[
                LspQuery::hover("saved initializer value", "module"),
                LspQuery::hover("saved initializer preview", "preview"),
            ],
            expect![[r#"
                // saved initializer value
                range: /src/lib.rs:1:10-1:18
                markdown:
                  ```rust
                  lsp_const_values::CAPACITY

                  pub const CAPACITY: usize = 2 * 8; // 16
                  ```

                // saved initializer preview
                range: /src/lib.rs:2:10-2:17
                markdown:
                  ```rust
                  lsp_const_values::ENABLED

                  pub const ENABLED: bool = true
                  ```
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn static_hover_uses_current_initializer_values() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_static_values"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub static CAPACITY: usize = 4;
        pub static LABEL: &str = "saved";
        pub static mut COUNTER: usize = 1;
        pub fn inspect() {}
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let current = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub static CAPA$module$CITY: usize = 1 << 10;
pub static LA$preview$BEL: &str = "current  label";
pub static mut COU$mutable$NTER: usize = 7 * 60 + 17;
pub fn inspect() {
    static LOCAL: usize = { 2 + 3 };
    static LOCAL_LABEL: &str = "local  label";
    let _ = LO$local$CAL;
    let _ = LOCAL_LA$local_preview$BEL;
}
"#,
        )
        .await;
    fixture
        .check_dirty_queries(
            &current,
            &[
                LspQuery::hover("edited module static value", "module"),
                LspQuery::hover("edited static initializer preview", "preview"),
                LspQuery::hover("mutable static initial value", "mutable"),
                LspQuery::hover("new body-local static value", "local"),
                LspQuery::hover("new body-local static initializer preview", "local_preview"),
            ],
            expect![[r#"
                // edited module static value
                range: /src/lib.rs:1:11-1:19
                markdown:
                  ```rust
                  lsp_static_values::CAPACITY

                  pub static CAPACITY: usize = 1 << 10; // 1024
                  ```

                // edited static initializer preview
                range: /src/lib.rs:2:11-2:16
                markdown:
                  ```rust
                  lsp_static_values::LABEL

                  pub static LABEL: &str = "current  label"
                  ```

                // mutable static initial value
                range: /src/lib.rs:3:15-3:22
                markdown:
                  ```rust
                  lsp_static_values::COUNTER

                  pub static mut COUNTER: usize = 7 * 60 + 17; // 437
                  ```

                // new body-local static value
                range: /src/lib.rs:7:12-7:17
                markdown:
                  ```rust
                  static LOCAL: usize = { 2 + 3 }; // 5
                  ```

                // new body-local static initializer preview
                range: /src/lib.rs:8:12-8:23
                markdown:
                  ```rust
                  static LOCAL_LABEL: &str = "local  label"
                  ```
            "#]],
        )
        .await;

    fixture.did_save_dirty(&current).await;
    fixture
        .check_dirty_queries(
            &current,
            &[
                LspQuery::hover("saved static initial value", "module"),
                LspQuery::hover("saved static initializer preview", "preview"),
                LspQuery::hover("saved mutable static initial value", "mutable"),
            ],
            expect![[r#"
                // saved static initial value
                range: /src/lib.rs:1:11-1:19
                markdown:
                  ```rust
                  lsp_static_values::CAPACITY

                  pub static CAPACITY: usize = 1 << 10; // 1024
                  ```

                // saved static initializer preview
                range: /src/lib.rs:2:11-2:16
                markdown:
                  ```rust
                  lsp_static_values::LABEL

                  pub static LABEL: &str = "current  label"
                  ```

                // saved mutable static initial value
                range: /src/lib.rs:3:15-3:22
                markdown:
                  ```rust
                  lsp_static_values::COUNTER

                  pub static mut COUNTER: usize = 7 * 60 + 17; // 437
                  ```
            "#]],
        )
        .await;
    fixture.shutdown().await;
}

#[tokio::test]
async fn document_reads_combine_current_locals_with_saved_global_semantics() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_current_document_reads"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub struct Name;

        pub struct User {
            pub name: Name,
        }

        pub fn make_user() -> User {
            User { name: Name }
        }

        pub fn inspect() {}

        pub fn untouched() {
            let saved = make_user();
        }

        pub fn keep(user: &User, count: u32) {}
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let current = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub struct Name;

pub struct User {
    pub name: Name,
}

pub fn make_user() -> User {
    User { name: Name }
}

$range_start$pub fn inspect() {
    let user = make_user();
    let alias = user;
    let _hover = alias.na$hover$me;
    let _copy = ali$definition$as;
    let _highlight = al$highlight$ias;
    let callback = |closure_user| -> User { closure_user };
    keep(&user, 1);
}$range_end$

pub fn untouched(_changed: usize) {
    let unrelated = make_user();
}

pub fn keep(user: &User, count: u32) {}
"#,
        )
        .await;

    fixture
        .check_dirty_queries(
            &current,
            &[
                LspQuery::hover("hover through a current local", "hover"),
                LspQuery::goto_definition("navigate to a current local", "definition"),
                LspQuery::document_highlight("highlight a current local", "highlight"),
                LspQuery::inlay_hint(
                    "hints for the selected current body",
                    "src/lib.rs",
                    "range_start",
                    "range_end",
                ),
            ],
            expect![[r#"
                // hover through a current local
                range: /src/lib.rs:14:23-14:27
                markdown:
                  ```rust
                  lsp_current_document_reads::User

                  pub name: Name
                  ```

                /src/lib.rs:13:8-13:13 // navigate to a current local

                // highlight a current local
                read 13:8-13:13
                read 14:17-14:22
                read 15:16-15:21
                read 16:21-16:26

                // hints for the selected current body
                `: User` type @ 12:12
                  tooltip:
                    ```rust
                    User
                    ```
                `: User` type @ 13:13
                  tooltip:
                    ```rust
                    User
                    ```
                `: Name` type @ 14:14
                  tooltip:
                    ```rust
                    Name
                    ```
                `: User` type @ 15:13
                  tooltip:
                    ```rust
                    User
                    ```
                `: User` type @ 16:18
                  tooltip:
                    ```rust
                    User
                    ```
                `: |User| -> User` type @ 17:16
                  tooltip:
                    ```rust
                    |User| -> User
                    ```
                `: User` type @ 17:32
                  tooltip:
                    ```rust
                    User
                    ```
                `count:` parameter @ 18:16
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn inlay_tooltips_show_concrete_binding_and_chain_types() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_inlay_tooltips"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub mod iter {
            // Declare the iterator language item locally so this fixture does not need rust-src.
            #[lang = "iterator"]
            pub trait Iterator { type Item; }
            pub struct Adapter<T>(pub T);
            impl<T> Iterator for Adapter<T> { type Item = T; }
            impl<T> Adapter<T> {
                pub fn step(self) -> Self { self }
            }
            pub fn adapter() -> Adapter<u8> { loop {} }
        }

        pub struct Wrapper<T>(pub T);

        $range_start$pub fn demo(wrapper: Wrapper<iter::Adapter<u8>>) {
            let iterator = iter::adapter();
            let chain = iter::adapter()
                .step()
                .step();
            let number = 1u32;
            let wrapped = wrapper;
        }$range_end$
        "#,
    )
    .await;

    fixture
        .check_queries(
            &[LspQuery::inlay_hint(
                "concrete type tooltips",
                "src/lib.rs",
                "range_start",
                "range_end",
            )],
            expect![[r#"
                // concrete type tooltips
                `: impl Iterator<Item = u8>` type @ 15:16
                  tooltip:
                    ```rust
                    Adapter<u8>
                    ```
                `: impl Iterator<Item = u8>` type @ 16:13
                  tooltip:
                    ```rust
                    Adapter<u8>
                    ```
                `impl Iterator<Item = u8>` type @ 17:15
                  tooltip:
                    ```rust
                    Adapter<u8>
                    ```
                `: u32` type @ 19:14
                  tooltip:
                    ```rust
                    u32
                    ```
                `: Wrapper<…>` type @ 20:15
                  tooltip:
                    ```rust
                    Wrapper<Adapter<u8>>
                    ```
            "#]],
        )
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn inlay_hints_shorten_nested_types_with_configurable_budgets() {
    let source = r#"
        //- /Cargo.toml
        [package]
        name = "lsp_nested_type_hints"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub mod iter {
            #[lang = "iterator"]
            pub trait Iterator { type Item; }
            pub struct Adapter<T>(pub T);
            impl<T> Iterator for Adapter<T> { type Item = T; }
        }
        pub struct Wrapper<T>(pub T);
        pub struct Result<T, E>(pub T, pub E);
        pub struct Failure;
        pub struct ÉlementAvecUnNomLongMaisLisible;
        pub struct ÉlémentTrèsLisibleAvecUnNomAssezLong;
        pub struct ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint;

        $start$pub fn demo(
            nested: &Wrapper<Result<iter::Adapter<ÉlementAvecUnNomLongMaisLisible>, Failure>>,
            tuple: (Wrapper<ÉlementAvecUnNomLongMaisLisible>, Wrapper<ÉlementAvecUnNomLongMaisLisible>),
            unicode: Wrapper<ÉlémentTrèsLisibleAvecUnNomAssezLong>,
            long: ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint,
        ) {
            let nested = nested;
            let tuple = tuple;
            let unicode = unicode;
            let long = long;
        }$end$
    "#;

    // Zero disables structural shortening; 45 also checks a Unicode label exactly at the budget.
    // The final case uses the configured default.
    for (max_length, expected) in [
        (
            Some(0),
            expect![[r#"
            // nested types
            `: &Wrapper<Result<impl Iterator<Item = ÉlementAvecUnNomLongMaisLisible>, Failure>>` type @ 19:14
              tooltip:
                ```rust
                &Wrapper<Result<Adapter<ÉlementAvecUnNomLongMaisLisible>, Failure>>
                ```
            `: (Wrapper<ÉlementAvecUnNomLongMaisLisible>, Wrapper<ÉlementAvecUnNomLongMaisLisible>)` type @ 20:13
              tooltip:
                ```rust
                (Wrapper<ÉlementAvecUnNomLongMaisLisible>, Wrapper<ÉlementAvecUnNomLongMaisLisible>)
                ```
            `: Wrapper<ÉlémentTrèsLisibleAvecUnNomAssezLong>` type @ 21:15
              tooltip:
                ```rust
                Wrapper<ÉlémentTrèsLisibleAvecUnNomAssezLong>
                ```
            `: ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint` type @ 22:12
              tooltip:
                ```rust
                ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint
                ```
        "#]],
        ),
        (
            Some(45),
            expect![[r#"
            // nested types
            `: &Wrapper<Result<…>>` type @ 19:14
              tooltip:
                ```rust
                &Wrapper<Result<Adapter<ÉlementAvecUnNomLongMaisLisible>, Failure>>
                ```
            `: (Wrapper<…>, Wrapper<…>)` type @ 20:13
              tooltip:
                ```rust
                (Wrapper<ÉlementAvecUnNomLongMaisLisible>, Wrapper<ÉlementAvecUnNomLongMaisLisible>)
                ```
            `: Wrapper<ÉlémentTrèsLisibleAvecUnNomAssezLong>` type @ 21:15
              tooltip:
                ```rust
                Wrapper<ÉlémentTrèsLisibleAvecUnNomAssezLong>
                ```
            `: ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint` type @ 22:12
              tooltip:
                ```rust
                ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint
                ```
        "#]],
        ),
        (
            None,
            expect![[r#"
            // nested types
            `: &Wrapper<Result<…>>` type @ 19:14
              tooltip:
                ```rust
                &Wrapper<Result<Adapter<ÉlementAvecUnNomLongMaisLisible>, Failure>>
                ```
            `: (Wrapper<…>, Wrapper<…>)` type @ 20:13
              tooltip:
                ```rust
                (Wrapper<ÉlementAvecUnNomLongMaisLisible>, Wrapper<ÉlementAvecUnNomLongMaisLisible>)
                ```
            `: Wrapper<…>` type @ 21:15
              tooltip:
                ```rust
                Wrapper<ÉlémentTrèsLisibleAvecUnNomAssezLong>
                ```
            `: ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint` type @ 22:12
              tooltip:
                ```rust
                ATypeNameThatIsLongerThanTheDefaultBudgetAndMustRemainWholeInEveryHint
                ```
        "#]],
        ),
    ] {
        let mut config = LspEngineFixture::engine_config();
        if let Some(max_length) = max_length {
            config.inlay_hints.max_length = max_length;
        }
        let fixture = LspEngineFixture::initialized_with_engine_config(source, config).await;
        fixture
            .check_queries(
                &[LspQuery::inlay_hint(
                    "nested types",
                    "src/lib.rs",
                    "start",
                    "end",
                )],
                expected,
            )
            .await;
        fixture.shutdown().await;
    }
}

#[tokio::test]
async fn document_highlights_saved_items_when_editor_source_is_exact() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_exact_document_highlights"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub trait Serv$0ice {} // highlight("highlight an exact trait item")

        pub fn insp$0ect() {} // highlight("highlight an exact function item")

        pub fn use_items<T: Service>() {
            inspect();
        }
        "#,
    )
    .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    fixture
        .check(expect![[r#"
            // highlight an exact trait item
            read 0:10-0:17
            read 4:20-4:27

            // highlight an exact function item
            read 2:7-2:14
            read 5:4-5:11
        "#]])
        .await;

    fixture.shutdown().await;
}

#[tokio::test]
async fn inlay_hints_skip_bodyless_declarations_and_leave_engine_available() {
    let fixture = LspEngineFixture::initialized(
        r#"
        //- /Cargo.toml
        [package]
        name = "lsp_bodyless_inlay"
        version = "0.1.0"
        edition = "2024"

        //- /src/lib.rs
        pub trait Service {
            fn required(&self);
        }

        pub struct Val$hover$ue;

        $range_start$pub fn inspect() {
            let value = Value;
        }$range_end$
        "#,
    )
    .await;

    fixture
        .check_queries(
            &[
                LspQuery::inlay_hint(
                    "saved inlay hints skip a trait method",
                    "src/lib.rs",
                    "range_start",
                    "range_end",
                ),
                LspQuery::hover("engine remains available after saved inlay hints", "hover"),
            ],
            expect![[r#"
                // saved inlay hints skip a trait method
                `: Value` type @ 7:13
                  tooltip:
                    ```rust
                    Value
                    ```

                // engine remains available after saved inlay hints
                range: /src/lib.rs:4:11-4:16
                markdown:
                  ```rust
                  lsp_bodyless_inlay::Value

                  pub struct Value
                  ```
            "#]],
        )
        .await;

    fixture.did_open_saved("src/lib.rs", 1).await;
    let dirty = fixture
        .did_change_full(
            "src/lib.rs",
            2,
            r#"
pub trait Service {
    fn required(&self);
}

pub struct Val$hover$ue;

$range_start$pub fn inspect() {
    let value = Value;
}$range_end$

fn unfinished
"#,
        )
        .await;

    fixture
        .check_dirty_queries(
            &dirty,
            &[
                LspQuery::inlay_hint(
                    "dirty inlay hints skip bodyless and unfinished items",
                    "src/lib.rs",
                    "range_start",
                    "range_end",
                ),
                LspQuery::hover("engine remains available after dirty inlay hints", "hover"),
            ],
            expect![[r#"
                // dirty inlay hints skip bodyless and unfinished items
                `: Value` type @ 8:13
                  tooltip:
                    ```rust
                    Value
                    ```

                // engine remains available after dirty inlay hints
                range: /src/lib.rs:5:11-5:16
                markdown:
                  ```rust
                  lsp_bodyless_inlay::Value

                  pub struct Value
                  ```
            "#]],
        )
        .await;

    fixture.shutdown().await;
}
