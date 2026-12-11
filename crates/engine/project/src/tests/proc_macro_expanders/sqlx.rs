use std::fs;

use cargo_metadata::Source;
use rg_ir_model::{PrimitiveTy, SignedIntTy};
use rg_workspace::{SysrootSources, WorkspaceLoweringConfig, WorkspaceMetadata};
use test_fixture::fixture_crate_with_markers;

use crate::{Project, SavedFileChange};

#[test]
fn external_cache_changes_refresh_inferred_sqlx_fields() {
    let (fixture, markers) = fixture_crate_with_markers(
        r#"
//- /Cargo.toml
[package]
name = "consumer"
version = "0.1.0"
edition = "2024"
[dependencies]
sqlx = { path = "sqlx" }
sqlx-macros = { path = "sqlx-macros" }

//- /src/lib.rs
pub fn field() {
    let row = sqlx_macros::expand_query!(source_file = "queries/value.sql").fetch();
    let val$column$ue = row.value;
}

//- /sqlx-macros/Cargo.toml
[package]
name = "sqlx-macros"
version = "0.8.6"
edition = "2024"
[lib]
proc-macro = true

//- /sqlx-macros/src/lib.rs
extern crate proc_macro;
#[proc_macro]
pub fn expand_query(input: proc_macro::TokenStream) -> proc_macro::TokenStream { input }

//- /sqlx/Cargo.toml
[package]
name = "sqlx"
version = "0.8.6"
edition = "2024"

//- /sqlx/src/lib.rs
pub struct Sqlite;
pub mod sqlite { pub struct SqliteRow; }
pub type Result<T> = core::result::Result<T, ()>;

pub struct Query<DB>(DB);
pub struct Map<O>(O);
pub fn query<DB>(_: &str) -> Query<DB> { loop {} }

impl<DB> Query<DB> {
    pub fn try_map<O, F: FnMut(sqlite::SqliteRow) -> Result<O>>(self, _: F) -> Map<O> { loop {} }
}

impl<O> Map<O> {
    pub fn fetch(self) -> O { loop {} }
}
"#,
    );
    let fixture = fixture.with_fake_sysroot();
    let mut metadata = fixture.metadata();
    // Select the bundled rule for the fixture's stand-in for the crates.io export.
    metadata
        .packages
        .iter_mut()
        .find(|package| package.name.as_str() == "sqlx-macros")
        .expect("fixture includes sqlx-macros")
        .source = Some(Source {
        repr: "registry+https://github.com/rust-lang/crates.io-index".into(),
    });
    let sysroot = SysrootSources::from_library_root(fixture.path("sysroot/library"))
        .expect("fixture has a sysroot");
    let workspace = WorkspaceMetadata::for_tests(metadata, WorkspaceLoweringConfig::default())
        .expect("fixture metadata lowers")
        .with_sysroot_sources(Some(sysroot));
    let mut project = Project::builder(workspace).build().expect("project builds");

    let position = markers.position("column");
    let field_type = |project: &Project| {
        project.inspect(|snapshot| {
            let context = snapshot
                .file_context_for_path(fixture.path(&position.path))
                .expect("look up the caller")
                .expect("caller is in the project");
            snapshot
                .analysis()
                .type_at(context.crate_ref, context.file, position.offset)
                .expect("look up the field type")
                .and_then(|ty| ty.primitive())
        })
    };

    let sql = "SELECT 1 AS value";
    let hash = "b8ccac726e885e4bae2a0596e87cc88c5113c16e87c3bdec2ffb0e09e49cb29e";
    fs::create_dir(fixture.path("queries")).unwrap();
    let query_file = fixture.path("queries/value.sql");
    fs::write(&query_file, sql).unwrap();
    let cache_dir = fixture.path(".sqlx");
    fs::create_dir(&cache_dir).unwrap();
    let cache = cache_dir.join(format!("query-{hash}.json"));
    let cache_contents = |type_info| {
        format!(
            r#"{{
                "db_name": "SQLite",
                "query": "{sql}",
                "hash": "{hash}",
                "describe": {{
                    "columns": [{{"name": "value", "type_info": "{type_info}", "ordinal": 0}}],
                    "nullable": [false]
                }}
            }}"#,
        )
    };

    assert_eq!(field_type(&project), None);
    for (type_info, expected) in [("Integer", SignedIntTy::I64), ("Int4", SignedIntTy::I32)] {
        fs::write(&cache, cache_contents(type_info)).unwrap();
        project
            .apply_changes([SavedFileChange::fs_path(&cache)])
            .expect("refresh the cache entry");
        assert_eq!(field_type(&project), Some(PrimitiveTy::SignedInt(expected)));
    }

    // The same Rust call loses its cached result when the SQL changes.
    fs::write(&query_file, "SELECT 2 AS value").unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&query_file)])
        .expect("refresh the written SQL");
    assert_eq!(field_type(&project), None);
    fs::write(&query_file, sql).unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&query_file)])
        .expect("restore the written SQL");
    assert_eq!(field_type(&project), Some(PrimitiveTy::DEFAULT_INT));

    fs::remove_file(&cache).unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&cache)])
        .expect("refresh the missing cache entry");
    assert_eq!(field_type(&project), None);
}
