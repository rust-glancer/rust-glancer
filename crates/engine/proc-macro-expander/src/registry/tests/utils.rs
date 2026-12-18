use std::{
    fs,
    path::{Path, PathBuf},
};

use cargo_metadata::semver::Version;
use rg_cfg_eval::CfgOptions;
use test_fixture::{CrateFixture, fixture_crate};

use crate::registry::{
    DisabledExpander, ProcExpanderRegistry, ProcExpanderRegistryOptions, ProcMacroPackage,
    SelectedExpander,
};

pub(super) struct RegistryFixture {
    fixture: CrateFixture,
    bundles: Vec<PathBuf>,
    registries: Vec<PathBuf>,
}

impl RegistryFixture {
    pub(super) fn new(files: &str) -> Self {
        let fixture = if files.is_empty() {
            CrateFixture::from_files([])
        } else {
            fixture_crate(files)
        };
        Self {
            fixture,
            bundles: Vec::new(),
            registries: Vec::new(),
        }
    }

    pub(super) fn path(&self, relative: &str) -> PathBuf {
        self.fixture.path(relative)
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

    pub(super) fn with_sources(mut self, bundles: &[&str], registries: &[&str]) -> Self {
        self.bundles = bundles.iter().map(|path| self.path(path)).collect();
        self.registries = registries.iter().map(|path| self.path(path)).collect();
        self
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

    pub(super) fn load(
        &self,
        disable: impl IntoIterator<Item = DisabledExpander>,
    ) -> ProcExpanderRegistry {
        ProcExpanderRegistry::load(
            &self.path(""),
            ProcExpanderRegistryOptions {
                bundles: self.bundles.clone(),
                registries: self.registries.clone(),
                disable: disable.into_iter().collect(),
            },
        )
        .expect("fixture registry configuration should be valid")
    }
}

pub(super) fn select(
    registry: &ProcExpanderRegistry,
    name: &str,
    version: &str,
    source: &str,
    features: &[&str],
) -> anyhow::Result<Vec<SelectedExpander>> {
    let mut cfg = CfgOptions::current_host();
    for feature in features {
        cfg.insert_key_value("feature", *feature);
    }
    registry.select(ProcMacroPackage {
        name,
        version: &Version::parse(version).expect("fixture uses a Cargo version"),
        source: Some(source),
        manifest: Path::new(""),
        cfg: &cfg,
    })
}

pub(super) fn export_names(selection: &[SelectedExpander]) -> Vec<&str> {
    selection
        .iter()
        .map(|expander| expander.definition.export.as_str())
        .collect()
}
