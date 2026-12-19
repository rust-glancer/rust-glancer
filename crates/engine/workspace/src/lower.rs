use std::{
    collections::{BTreeSet, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
};

use rg_cfg_eval::CfgOptions;
use rg_proc_macro_expander::registry::{ProcExpanderRegistry, ProcMacroPackage};
use rg_std::MemorySize;
use rg_text::RustEdition;

use crate::{
    CargoTarget, LoadedCargoMetadata, Package, PackageDependency, PackageId, PackageOrigin,
    ProcMacroConfig, TargetKind, WorkspaceMetadata, WorkspaceMetadataError,
    WorkspaceMetadataResult, build_outputs::CargoBuildOutputDiscovery, path::canonicalize_path,
    workspace_config::WorkspaceConfig,
};

/// Analysis-facing cfg options applied while lowering Cargo metadata.
#[derive(Debug, Clone, PartialEq, Eq, Default, MemorySize)]
pub struct WorkspaceLoweringConfig {
    cfg_test: bool,
    cfg_atoms: Vec<String>,
    proc_macros: ProcMacroConfig,
}

impl WorkspaceLoweringConfig {
    pub fn proc_macros(mut self, config: ProcMacroConfig) -> Self {
        self.proc_macros = config;
        self
    }

    pub fn cfg_test(mut self, enabled: bool) -> Self {
        self.cfg_test = enabled;
        self
    }

    pub fn is_cfg_test_enabled(&self) -> bool {
        self.cfg_test
    }

    pub fn custom_cfg_atoms(mut self, atoms: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.cfg_atoms.clear();
        for atom in atoms {
            let atom = atom.into().trim().to_string();
            if !atom.is_empty() && !self.cfg_atoms.contains(&atom) {
                self.cfg_atoms.push(atom);
            }
        }
        self
    }

    pub fn cfg_atoms(&self) -> &[String] {
        &self.cfg_atoms
    }
}

impl WorkspaceMetadata {
    /// Lowers raw Cargo metadata into the normalized workspace model.
    pub fn lower(
        loaded: LoadedCargoMetadata,
        config: WorkspaceLoweringConfig,
    ) -> WorkspaceMetadataResult<Self> {
        CargoMetadataLowerer::lower(loaded, config)
    }

    /// Lowers fixture metadata with current-host cfg facts.
    ///
    /// This is intended for tests, where fixture metadata is generated for the current host. Real
    /// Cargo metadata loading should pass the cfg facts returned by `CargoMetadataConfig`.
    pub fn for_tests(
        metadata: cargo_metadata::Metadata,
        config: WorkspaceLoweringConfig,
    ) -> WorkspaceMetadataResult<Self> {
        Self::lower(
            LoadedCargoMetadata {
                metadata,
                target_cfg: CfgOptions::current_host(),
                configured_lockfile: None,
            },
            config,
        )
    }
}

impl From<cargo_metadata::PackageId> for PackageId {
    fn from(id: cargo_metadata::PackageId) -> Self {
        Self(id.repr)
    }
}

impl From<&cargo_metadata::PackageId> for PackageId {
    fn from(id: &cargo_metadata::PackageId) -> Self {
        id.clone().into()
    }
}

/// Lowers Cargo's transport model into the normalized workspace graph used by analysis.
struct CargoMetadataLowerer {
    target_cfg: CfgOptions,
    config: WorkspaceLoweringConfig,
    workspace_members: HashSet<PackageId>,
    dependencies_by_package: HashMap<PackageId, Vec<PackageDependency>>,
    features_by_package: HashMap<PackageId, Vec<String>>,
}

impl CargoMetadataLowerer {
    fn lower(
        loaded: LoadedCargoMetadata,
        config: WorkspaceLoweringConfig,
    ) -> WorkspaceMetadataResult<WorkspaceMetadata> {
        let LoadedCargoMetadata {
            metadata,
            target_cfg,
            configured_lockfile,
        } = loaded;
        let workspace_root = canonicalize_path(metadata.workspace_root.as_std_path())
            .map_err(WorkspaceMetadataError::Path)?;
        let cargo_target_dir = canonicalize_path(metadata.target_directory.as_std_path())
            .unwrap_or_else(|_| metadata.target_directory.as_std_path().to_path_buf());
        let cargo_build_dir = metadata.build_directory.as_ref().map(|directory| {
            canonicalize_path(directory.as_std_path())
                .unwrap_or_else(|_| directory.as_std_path().to_path_buf())
        });
        let options = WorkspaceConfig::proc_expander_options(&workspace_root, &config.proc_macros)?;
        let expander_registry = ProcExpanderRegistry::load(&workspace_root, options)
            .map_err(|error| WorkspaceMetadataError::ExpanderRegistry(error.into()))?;
        let lowerer = Self::new(&metadata, target_cfg, config);
        let mut packages = metadata
            .packages
            .into_iter()
            .map(|package| lowerer.package(package, &expander_registry))
            .collect::<WorkspaceMetadataResult<Vec<_>>>()?;

        // Cargo build outputs are optional evidence left by a user build. Scan them while packages
        // are still workspace metadata so recovered build-script cfg affects initial ItemTree
        // lowering, and so Parse can retain the matching compile-time environment for eager
        // `include!` paths.
        // A missing or unfamiliar build directory must not prevent source-only analysis.
        let cargo_build_output_stats = CargoBuildOutputDiscovery::apply(
            &workspace_root,
            cargo_build_dir.as_deref(),
            &cargo_target_dir,
            packages.as_mut_slice(),
        );

        Ok(WorkspaceMetadata::from_parts(
            workspace_root,
            configured_lockfile,
            cargo_target_dir,
            cargo_build_output_stats,
            lowerer.target_cfg,
            packages,
        ))
    }

    fn new(
        metadata: &cargo_metadata::Metadata,
        target_cfg: CfgOptions,
        config: WorkspaceLoweringConfig,
    ) -> Self {
        Self {
            target_cfg,
            config,
            workspace_members: metadata
                .workspace_members
                .iter()
                .map(PackageId::from)
                .collect(),
            dependencies_by_package: metadata
                .resolve
                .as_ref()
                .map(Self::dependencies)
                .unwrap_or_default(),
            features_by_package: metadata
                .resolve
                .as_ref()
                .map(Self::active_features)
                .unwrap_or_default(),
        }
    }

    fn package(
        &self,
        package: cargo_metadata::Package,
        expander_registry: &ProcExpanderRegistry,
    ) -> WorkspaceMetadataResult<Package> {
        let package_id = PackageId::from(&package.id);
        let mut cfg_options = self.target_cfg.clone();
        let mut declared_features = package
            .features
            .keys()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        declared_features.sort();

        // Custom atoms model `rustc --cfg` and apply to every Cargo package in this metadata
        // graph. `cfg(test)` stays separate because it is an analysis mode for workspace roots.
        for atom in self.config.cfg_atoms() {
            cfg_options.insert_atom(atom);
        }
        for feature in self
            .features_by_package
            .get(&package_id)
            .into_iter()
            .flatten()
        {
            cfg_options.insert_key_value("feature", feature);
        }

        let is_workspace_member = self.workspace_members.contains(&package_id);
        if is_workspace_member && self.config.is_cfg_test_enabled() {
            // `cfg(test)` is an analysis mode for roots the user works on, not a target platform
            // fact or third-party package feature.
            cfg_options.insert_atom("test");
        }
        let raw_manifest_path = package.manifest_path.as_std_path();
        let manifest_path =
            canonicalize_path(raw_manifest_path).map_err(WorkspaceMetadataError::Path)?;
        let raw_package_root = raw_manifest_path
            .parent()
            .expect("Cargo package manifest path should have a parent directory");
        let package_root = manifest_path
            .parent()
            .expect("canonical package manifest path should have a parent directory");
        let targets: Vec<_> = package
            .targets
            .iter()
            .map(|target| {
                self.target(
                    target,
                    &package,
                    raw_package_root,
                    package_root,
                    is_workspace_member,
                )
            })
            .collect::<WorkspaceMetadataResult<Vec<_>>>()?
            .into_iter()
            .flatten()
            .collect();

        let proc_macro_expanders = if targets
            .iter()
            .any(|target| target.kind == TargetKind::ProcMacro)
        {
            let source = package.source.as_ref().map(|source| {
                if source.is_crates_io() {
                    "crates-io"
                } else {
                    source.repr.as_str()
                }
            });
            expander_registry
                .select(ProcMacroPackage {
                    name: package.name.as_str(),
                    version: &package.version,
                    source,
                    manifest: &manifest_path,
                    cfg: &cfg_options,
                })
                .map_err(|error| WorkspaceMetadataError::ExpanderRegistry(error.into()))?
        } else {
            Vec::new()
        };

        Ok(Package {
            id: package_id.clone(),
            proc_macro_expanders,
            name: package.name.to_string(),
            edition: Self::rust_edition(package.edition),
            origin: if is_workspace_member {
                PackageOrigin::Workspace
            } else if package.source.as_ref().is_some_and(|source| {
                source.repr.starts_with("registry+") || source.repr.starts_with("sparse+")
            }) {
                PackageOrigin::RegistryDependency
            } else {
                PackageOrigin::OtherDependency
            },
            is_workspace_member,
            manifest_path,
            cfg_options,
            declared_features,
            cargo_generated_sources: None,
            targets,
            dependencies: self
                .dependencies_by_package
                .get(&package_id)
                .cloned()
                .unwrap_or_default(),
        })
    }

    fn target(
        &self,
        target: &cargo_metadata::Target,
        package: &cargo_metadata::Package,
        raw_package_root: &Path,
        package_root: &Path,
        is_workspace_member: bool,
    ) -> WorkspaceMetadataResult<Option<CargoTarget>> {
        let Some(src_path) = Self::normalize_target_src_path(
            target.src_path.as_std_path(),
            raw_package_root,
            package_root,
            is_workspace_member,
        )?
        else {
            return Ok(None);
        };

        Ok(Some(CargoTarget {
            name: target.name.to_string(),
            kind: self.target_kind(target),
            required_features: target.required_features.clone(),
            runnable_features: Self::runnable_features(package, &target.required_features),
            src_path,
        }))
    }

    /// Cargo's resolved graph already includes the workspace feature selection. Launching
    /// a target can add more, e.g. an example requires `demo` and `demo = ["inner"]`.
    fn runnable_features(package: &cargo_metadata::Package, required: &[String]) -> Vec<String> {
        let mut pending: Vec<_> = required.iter().map(String::as_str).collect();
        let mut enabled = BTreeSet::new();
        while let Some(feature) = pending.pop() {
            // `dep:foo` and `foo?/bar` don't activate local features. A strong
            // `foo/bar` can activate the optional dependency's implicit feature.
            if feature.starts_with("dep:") {
                continue;
            }
            let name = if let Some((dependency, _)) = feature.split_once('/') {
                if dependency.ends_with('?')
                    || !package.dependencies.iter().any(|dep| {
                        dep.optional && dep.rename.as_deref().unwrap_or(&dep.name) == dependency
                    })
                {
                    continue;
                }
                dependency
            } else {
                feature
            };
            if let Some(children) = package.features.get(name)
                && enabled.insert(name)
            {
                pending.extend(children.iter().map(String::as_str));
            }
        }
        enabled.into_iter().map(str::to_owned).collect()
    }

    fn normalize_target_src_path(
        path: &Path,
        raw_package_root: &Path,
        package_root: &Path,
        is_workspace_member: bool,
    ) -> WorkspaceMetadataResult<Option<PathBuf>> {
        match canonicalize_path(path) {
            Ok(path) => Ok(Some(path)),
            Err(error) if error.kind() == io::ErrorKind::NotFound && !is_workspace_member => {
                Ok(None)
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                // Keep workspace target identity stable across the edit that declares a target and
                // the later edit that materializes its file. Non-workspace targets do not
                // participate in that save flow, so missing ones are filtered out above.
                let relative_path = path
                    .strip_prefix(raw_package_root)
                    .map_err(|_| WorkspaceMetadataError::Path(error))?;
                Ok(Some(package_root.join(relative_path)))
            }
            Err(error) => Err(WorkspaceMetadataError::Path(error)),
        }
    }

    fn target_kind(&self, target: &cargo_metadata::Target) -> TargetKind {
        if target.is_kind(cargo_metadata::TargetKind::ProcMacro) {
            TargetKind::ProcMacro
        } else if target.kind.iter().any(|kind| {
            matches!(
                kind,
                cargo_metadata::TargetKind::Lib
                    | cargo_metadata::TargetKind::RLib
                    | cargo_metadata::TargetKind::DyLib
            )
        }) {
            TargetKind::Lib
        } else if target.is_kind(cargo_metadata::TargetKind::Bin) {
            TargetKind::Bin
        } else if target.is_kind(cargo_metadata::TargetKind::Example) {
            TargetKind::Example
        } else if target.is_kind(cargo_metadata::TargetKind::Test) {
            TargetKind::Test
        } else if target.is_kind(cargo_metadata::TargetKind::Bench) {
            TargetKind::Bench
        } else if target.is_kind(cargo_metadata::TargetKind::CustomBuild) {
            TargetKind::CustomBuild
        } else {
            let fallback = target
                .kind
                .first()
                .map(|kind| kind.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            TargetKind::Other(fallback)
        }
    }

    fn dependencies(
        resolve: &cargo_metadata::Resolve,
    ) -> HashMap<PackageId, Vec<PackageDependency>> {
        resolve
            .nodes
            .iter()
            .map(|node| {
                (
                    PackageId::from(&node.id),
                    node.deps.iter().map(Self::dependency).collect::<Vec<_>>(),
                )
            })
            .collect()
    }

    fn dependency(dependency: &cargo_metadata::NodeDep) -> PackageDependency {
        let mut is_normal = dependency.dep_kinds.is_empty();
        let mut is_build = false;
        let mut is_dev = false;

        // Cargo may report separate platform-specific entries for the same dependency kind.
        // Until we analyze a concrete target platform, each listed kind is potentially relevant.
        for kind in &dependency.dep_kinds {
            match kind.kind {
                cargo_metadata::DependencyKind::Normal => is_normal = true,
                cargo_metadata::DependencyKind::Development => is_dev = true,
                cargo_metadata::DependencyKind::Build => is_build = true,
                // Keep future Cargo dependency kinds resolvable instead of silently dropping them.
                cargo_metadata::DependencyKind::Unknown => is_normal = true,
            }
        }

        PackageDependency::new(
            PackageId::from(&dependency.pkg),
            dependency.name.clone(),
            is_normal,
            is_build,
            is_dev,
        )
    }

    fn active_features(resolve: &cargo_metadata::Resolve) -> HashMap<PackageId, Vec<String>> {
        resolve
            .nodes
            .iter()
            .map(|node| {
                let mut features = node
                    .features
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>();
                features.sort();
                features.dedup();
                (PackageId::from(&node.id), features)
            })
            .collect()
    }

    /// Converts Cargo's transport enum without making the language edition depend on Cargo.
    fn rust_edition(edition: cargo_metadata::Edition) -> RustEdition {
        match edition {
            cargo_metadata::Edition::E2015 => RustEdition::Edition2015,
            cargo_metadata::Edition::E2018 => RustEdition::Edition2018,
            cargo_metadata::Edition::E2021 => RustEdition::Edition2021,
            cargo_metadata::Edition::E2024 => RustEdition::Edition2024,
            // Cargo parses a few future-edition placeholders. Until rust-src exposes matching
            // prelude modules, resolve them through the newest edition we understand.
            _ => RustEdition::Edition2024,
        }
    }
}
