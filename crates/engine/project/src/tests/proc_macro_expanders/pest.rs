use std::{fs, sync::Arc};

use rg_analysis::CompletionQuery;
use test_fixture::fixture_crate_with_markers;

use super::utils::{ObservedPaths, builder_with_bundled_expander};
use crate::{Project, ProjectSnapshot, SavedFileChange};

#[test]
fn pest_rule_completions_follow_the_saved_grammar() {
    let (fixture, markers) = fixture_crate_with_markers(include_str!("pest.fixture"));
    let fixture = fixture.with_fake_sysroot();
    let observed = Arc::new(ObservedPaths::default());
    let mut project = builder_with_bundled_expander(&fixture, "pest_derive")
        .path_observer(observed.clone())
        .build()
        .unwrap();
    let preferred = fixture.path("app/syntax.txt");
    let grammar = fixture.path("app/src/syntax.txt");
    assert!(observed.contains(&preferred));
    assert!(observed.contains(&grammar));

    let position = |snapshot: &ProjectSnapshot<'_>, label| {
        let marker = markers.position(label);
        let context = snapshot
            .file_context_for_path(fixture.path(&marker.path))
            .expect("look up the caller")
            .expect("caller is in the project");
        (context, marker.offset)
    };
    let rule_completions = |project: &Project, label| {
        project.inspect(|snapshot| {
            let (context, offset) = position(&snapshot, label);
            let completions = snapshot
                .analysis()
                .completions_at(CompletionQuery::new(
                    context.crate_ref,
                    context.file,
                    offset,
                ))
                .expect("complete the Rule path");
            completions
                .items
                .into_iter()
                .filter_map(|item| item.label.starts_with("entry_").then_some(item.label))
                .collect::<Vec<_>>()
        })
    };

    assert_eq!(rule_completions(&project, "inline"), ["entry_inline"]);
    assert!(rule_completions(&project, "file").is_empty());

    project.inspect(|snapshot| {
        let (context, offset) = position(&snapshot, "inline_doc");
        let hover = snapshot
            .analysis()
            .hover(context.crate_ref, context.file, offset)
            .expect("hover the rule")
            .expect("the generated rule resolves");
        assert_eq!(
            hover.blocks.iter().find_map(|block| block.docs.as_deref()),
            Some("Inline entry point.")
        );
    });

    for (text, expected) in [
        ("entry_old = { ANY }", "entry_old"),
        ("entry_new = { ASCII_DIGIT }", "entry_new"),
    ] {
        fs::write(&grammar, text).unwrap();
        project
            .apply_changes([SavedFileChange::fs_path(&grammar)])
            .unwrap();
        assert_eq!(rule_completions(&project, "file"), [expected]);
    }

    // Creating the missing package-level file takes precedence over the src/ fallback.
    fs::write(&preferred, "entry_root = { ANY }").unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&preferred)])
        .unwrap();
    assert_eq!(rule_completions(&project, "file"), ["entry_root"]);
    fs::remove_file(&preferred).unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&preferred)])
        .unwrap();
    assert_eq!(rule_completions(&project, "file"), ["entry_new"]);

    fs::remove_file(&grammar).unwrap();
    project
        .apply_changes([SavedFileChange::fs_path(&grammar)])
        .unwrap();
    assert!(rule_completions(&project, "file").is_empty());
}
