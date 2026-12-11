use cargo_metadata::Source;
use rg_workspace::{SysrootSources, WorkspaceLoweringConfig, WorkspaceMetadata};
use test_fixture::CrateFixture;

use crate::Project;

/// Select the bundled expander for a local stand-in for its crates.io package.
pub(super) fn project_with_bundled_expander(fixture: &CrateFixture, package: &str) -> Project {
    let mut metadata = fixture.metadata();
    let package = metadata
        .packages
        .iter_mut()
        .find(|candidate| candidate.name.as_str() == package)
        .expect("fixture includes the proc-macro package");
    package.source = Some(Source {
        repr: "registry+https://github.com/rust-lang/crates.io-index".into(),
    });
    let sysroot = SysrootSources::from_library_root(fixture.path("sysroot/library"))
        .expect("fixture has a sysroot");
    let workspace = WorkspaceMetadata::for_tests(metadata, WorkspaceLoweringConfig::default())
        .expect("fixture metadata lowers")
        .with_sysroot_sources(Some(sysroot));
    Project::builder(workspace).build().expect("project builds")
}
