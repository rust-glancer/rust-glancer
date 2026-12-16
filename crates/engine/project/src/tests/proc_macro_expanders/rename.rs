//! Check rename across generated declarations using the same file selection as the editor.

use rg_analysis::{ReferenceQuery, ReferenceSearchKind};
use rg_std::CancellationToken;
use test_fixture::{CrateFixture, FixtureMarkers, fixture_crate_with_markers};

use super::utils::project_with_bundled_expander;
use crate::Project;

#[test]
fn rename_updates_written_names_and_serde_references_across_derives() {
    let fixture = RenameFixture::new(include_str!("derive_rename.fixture"), "serde_derive");

    // A generated impl can mention Record again. Edit its declaration only
    // once. The wire name "value" is not a reference to the Rust field.
    fixture.check("Entry", &["record", "record_ref"], &[]);
    fixture.check("amount", &["field", "field_ref"], &[]);
    fixture.check("Item", &["shadow", "qualified"], &[]);
    fixture.check(
        "Id",
        &["alias", "direct", "nested", "bound", "generic"],
        &[],
    );
}

#[test]
fn rename_follows_builder_names_from_the_declaration_and_its_uses() {
    let fixture = RenameFixture::new(
        include_str!("builder_rename.fixture"),
        "derive_builder_macro",
    );

    // The file using OrderBuilder never mentions Order directly.
    fixture.check(
        "Purchase",
        &["order", "type_use"],
        &[("builder", "PurchaseBuilder")],
    );
    fixture.check(
        "total",
        &["field", "field_use"],
        &[("setter", "total"), ("try_setter", "try_total")],
    );
    // Both ends of try_t match t. Never rewrite the t in the prefix.
    fixture.check("time", &["short"], &[]);
}

#[test]
fn rename_follows_mock_names_from_the_trait_and_its_uses() {
    let fixture = RenameFixture::new(include_str!("mock_rename.fixture"), "mockall_derive");

    fixture.check(
        "Search",
        &["lookup", "trait_use"],
        &[("mock", "MockSearch")],
    );
    fixture.check(
        "provide",
        &["item", "call"],
        &[("expect", "expect_provide")],
    );
}

struct RenameFixture {
    fixture: CrateFixture,
    markers: FixtureMarkers,
    project: Project,
}

impl RenameFixture {
    fn new(spec: &str, package: &str) -> Self {
        let (fixture, markers) = fixture_crate_with_markers(spec);
        let fixture = fixture.with_fake_sysroot();
        let project = project_with_bundled_expander(&fixture, package);
        Self {
            fixture,
            markers,
            project,
        }
    }

    /// Start at each written occurrence. All requests should update the same
    /// Rust names, including uses of declarations generated from those names.
    fn check(&self, new_name: &str, written: &[&str], generated: &[(&str, &str)]) {
        self.project.inspect(|snapshot| {
            let analysis = snapshot.analysis();
            let position = |marker| {
                let pos = self.markers.position(marker);
                let context = snapshot
                    .file_context_for_path(self.fixture.path(&pos.path))
                    .unwrap()
                    .unwrap();
                (context, pos.offset)
            };
            let expected = written
                .iter()
                .map(|&marker| (marker, new_name))
                .chain(generated.iter().copied())
                .map(|(marker, name)| {
                    let (context, offset) = position(marker);
                    (context.file, offset, name)
                })
                .collect::<Vec<_>>();

            // A generated declaration has no independent name to edit.
            for &(marker, _) in generated {
                let (context, at) = position(marker);
                assert!(
                    analysis
                        .prepare_rename(context.crate_ref, context.file, at)
                        .unwrap()
                        .is_none(),
                    "{marker}"
                );
            }

            for &start in written {
                let (context, at) = position(start);
                let krate = context.crate_ref;
                let file = context.file;
                assert!(
                    analysis.prepare_rename(krate, file, at).unwrap().is_some(),
                    "{start}"
                );
                let selection = analysis
                    .reference_source_selection(krate, file, at, ReferenceSearchKind::Rename)
                    .unwrap();
                let crates = [krate];
                let files = snapshot
                    .reference_search_files(&crates, &selection, &CancellationToken::new())
                    .unwrap();
                let query = match files.as_deref() {
                    Some(files) => ReferenceQuery::find_references_in_files(files, true),
                    None => ReferenceQuery::find_references(&crates, true),
                };
                let result = analysis
                    .rename(krate, file, at, new_name, query)
                    .unwrap()
                    .unwrap();
                let actual = result
                    .edits
                    .iter()
                    .map(|e| (e.file_id, e.span.start, e.new_text.as_str()))
                    .collect::<Vec<_>>();
                assert_eq!(actual.len(), expected.len(), "{start}: {actual:?}");
                for edit in &expected {
                    assert!(
                        actual.contains(edit),
                        "{start}: missing {edit:?} in {actual:?}"
                    );
                }
            }
        });
    }
}
