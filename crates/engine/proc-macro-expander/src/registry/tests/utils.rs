use std::{
    fs,
    path::{Path, PathBuf},
};

use cargo_metadata::semver::Version;
use rg_cfg_eval::CfgOptions;
use test_fixture::{CrateFixture, fixture_crate};

use crate::registry::{CONFIG_PATH, ProcExpanderRegistry, ProcMacroPackage, SelectedExpander};

pub(super) struct RegistryFixture(CrateFixture);

impl RegistryFixture {
    pub(super) fn new(files: &str) -> Self {
        Self(fixture_crate(files))
    }

    pub(super) fn path(&self, relative: &str) -> PathBuf {
        self.0.path(relative)
    }

    #[track_caller]
    pub(super) fn read(&self, relative: &str) -> String {
        let path = self.path(relative);
        fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
    }

    #[track_caller]
    pub(super) fn write(&self, relative: &str, contents: impl AsRef<str>) {
        let path = self.path(relative);
        let parent = path.parent().expect("fixture path has a parent");
        fs::create_dir_all(parent)
            .unwrap_or_else(|error| panic!("create {}: {error}", parent.display()));
        fs::write(&path, contents.as_ref())
            .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
    }

    #[track_caller]
    pub(super) fn append(&self, relative: &str, contents: &str) {
        let mut file = self.read(relative);
        file.push_str(contents);
        self.write(relative, file);
    }

    #[track_caller]
    pub(super) fn configure(&self, config: impl AsRef<str>) {
        self.write(CONFIG_PATH, config);
    }

    /// A derive bundle with a crates.io lower bound of 1.2. Its rule only needs
    /// to be valid Rust so the tests can focus on which bundle supplies it.
    #[track_caller]
    pub(super) fn derive_bundle(&self, directory: &str, package: &str, export: &str) {
        self.write(
            &format!("{directory}/bundle.toml"),
            format!(
                r#"format = 1
edition = "2024"
[applies]
package = "{package}"
source = "crates-io"
version = ">=1.2"
[[macros]]
kind = "derive"
export = "{export}"
rules = "rules.rge"
"#
            ),
        );
        self.write(
            &format!("{directory}/rules.rge"),
            format!("macro_rules! {export} {{ derive() ($item:item) => {{ struct Made; }}; }}"),
        );
    }

    /// Reload from disk so selection sees edits made since the previous query.
    pub(super) fn load(&self) -> ProcExpanderRegistry {
        ProcExpanderRegistry::load(&self.path(""))
            .expect("fixture registry configuration should be valid")
    }
}

pub(super) fn select(
    registry: &ProcExpanderRegistry,
    name: &str,
    version: &str,
    source: &str,
) -> anyhow::Result<Vec<SelectedExpander>> {
    registry.select(ProcMacroPackage {
        name,
        version: &Version::parse(version).expect("fixture uses a Cargo version"),
        source: Some(source),
        manifest: Path::new(""),
        cfg: &CfgOptions::current_host(),
    })
}

pub(super) fn export_names(selection: &[SelectedExpander]) -> Vec<&str> {
    selection
        .iter()
        .map(|expander| expander.definition.export.as_str())
        .collect()
}
