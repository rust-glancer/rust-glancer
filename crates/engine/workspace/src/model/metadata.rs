use std::{
    collections::{HashMap, HashSet},
    mem,
    path::{Path, PathBuf},
    sync::Arc,
};

use rg_cfg_eval::CfgOptions;
use rg_ir_model::{CrateId, CrateRef, PackageSlot};
use rg_std::{MemorySize, NativeOsString, NormalizedPathBuf};
use rg_text::RustEdition;

use super::{
    dependency::PackageDependency,
    package::{Package, PackageId, PackageOrigin},
    target::{CargoTarget, TargetKind},
};
use crate::{
    CargoBuildOutputScanStats, ExpanderDefinitionInput, PackageInput, SysrootCrate, SysrootSources,
    TargetInput, WorkspaceInput, cargo_lockfile::LOCKFILE_NAME,
};

/// Normalized workspace metadata used by the analysis pipeline.
///
/// It keeps only the fields and semantics the later phases care about. Filesystem roots are
/// canonicalized at construction so save handling can compare paths directly without each phase
/// defending against the original path spelling. Missing non-workspace targets are omitted because
/// they cannot be parsed or reached through local save handling.
#[derive(Debug, Clone, MemorySize)]
pub struct WorkspaceMetadata {
    workspace_root: PathBuf,
    lockfile: PathBuf,
    cargo_target_dir: PathBuf,
    /// Diagnostics from loading this snapshot, not part of the workspace's semantic identity.
    cargo_build_output_stats: CargoBuildOutputScanStats,
    // Target/platform cfg facts are kept separate from package cfgs, which additionally include
    // Cargo features active for that package.
    target_cfg_options: CfgOptions,
    packages: Vec<Package>,
    package_by_id: HashMap<PackageId, PackageSlot>,
}

impl PartialEq for WorkspaceMetadata {
    fn eq(&self, other: &Self) -> bool {
        self.workspace_root == other.workspace_root
            && self.lockfile == other.lockfile
            && self.cargo_target_dir == other.cargo_target_dir
            && self.target_cfg_options == other.target_cfg_options
            && self.packages == other.packages
            && self.package_by_id == other.package_by_id
    }
}

impl Eq for WorkspaceMetadata {}

impl WorkspaceMetadata {
    pub(crate) fn from_parts(
        workspace_root: PathBuf,
        configured_lockfile: Option<PathBuf>,
        cargo_target_dir: PathBuf,
        cargo_build_output_stats: CargoBuildOutputScanStats,
        target_cfg_options: CfgOptions,
        packages: Vec<Package>,
    ) -> Self {
        let lockfile = configured_lockfile.unwrap_or_else(|| workspace_root.join(LOCKFILE_NAME));
        let lockfile = NormalizedPathBuf::from_absolute(&lockfile)
            .map(NormalizedPathBuf::into_path_buf)
            .unwrap_or(lockfile);
        let package_by_id = Self::package_index(&packages);
        Self {
            workspace_root,
            lockfile,
            cargo_target_dir,
            cargo_build_output_stats,
            target_cfg_options,
            packages,
            package_by_id,
        }
    }

    pub fn lockfile(&self) -> &Path {
        &self.lockfile
    }

    /// Saved files under a registry package or the installed Rust library change much less
    /// often than workspace sources. Include the whole library tree for files shared between
    /// sysroot crates, such as stdarch. Editable roots can sit inside an installed tree;
    /// the source reader selects the closest root for each file or module path it probes.
    pub fn source_durability_roots(&self) -> impl Iterator<Item = (&Path, ajika::Durability)> {
        use ajika::Durability::{High, Medium};

        let packages = self.packages.iter().filter_map(|package| {
            let durability = match package.origin {
                PackageOrigin::RegistryDependency => High,
                PackageOrigin::Workspace | PackageOrigin::OtherDependency => Medium,
                PackageOrigin::Sysroot(_) => return None,
            };
            Some((package.root_dir(), durability))
        });
        [
            (self.workspace_root(), Medium),
            (self.cargo_target_dir(), Medium),
        ]
        .into_iter()
        .chain(self.sysroot_library_root().map(|root| (root, High)))
        .chain(packages)
    }

    /// Captures the settings used to interpret source and find target entrypoints.
    pub fn write_inputs(&self, update: &mut ajika::InputUpdate) -> ajika::Result<()> {
        update.forget_all(PackageInput::EDITION);
        update.forget_all(PackageInput::CFG);
        update.forget_all(PackageInput::NAME);
        update.forget_all(PackageInput::ROOT_DIR);
        update.forget_all(PackageInput::ORIGIN);
        update.forget_all(ExpanderDefinitionInput::DEFINITION);
        update.forget_all(ExpanderDefinitionInput::DOCUMENTATION);
        update.forget_all(ExpanderDefinitionInput::BUILTIN);
        update.forget_all(PackageInput::EXPANDERS_IN_DEPENDENCIES);
        // Follow reverse dependencies once. Unrelated targets and the sysroot can keep
        // collecting declarations without opening annotated source for macro lookup.
        let mut dependents = vec![Vec::new(); self.packages.len()];
        let mut reachable = vec![false; self.packages.len()];
        let mut pending = Vec::new();
        for (slot, package) in self.packages.iter().enumerate() {
            if !package.proc_macro_expanders.is_empty() {
                // Integration tests and examples can import their own proc-macro library.
                reachable[slot] = true;
                pending.push(slot);
            }
            for dep in &package.dependencies {
                if let Some(dependency) = self.package_by_id.get(dep.package_id()) {
                    dependents[dependency.0].push(slot);
                }
            }
        }
        while let Some(slot) = pending.pop() {
            for &consumer in &dependents[slot] {
                if !mem::replace(&mut reachable[consumer], true) {
                    pending.push(consumer);
                }
            }
        }
        update.forget_all(PackageInput::GENERATED_SOURCES);
        update.forget_all(TargetInput::ROOT_PATH);
        update.forget_all(TargetInput::NAME);
        update.forget_all(TargetInput::KIND);
        update.forget_all(TargetInput::RUNNABLE_FEATURES);
        for (slot, package) in self.packages().iter().enumerate() {
            let slot = PackageSlot(slot);
            let input = PackageInput::at(slot);
            input.set_edition(update, package.edition)?;
            input.set_cfg(update, package.cfg_options.clone())?;
            input.set_name(update, package.name.clone())?;
            input.set_root_dir(
                update,
                NativeOsString::from_os_str(package.root_dir().as_os_str()),
            )?;
            input.set_origin(update, package.origin.clone())?;
            input.set_expanders_in_dependencies(update, reachable[slot.0])?;
            for expander in &package.proc_macro_expanders {
                let definition = &expander.definition;
                let input =
                    ExpanderDefinitionInput::at((slot, definition.kind, definition.export.clone()));
                input.set_definition(update, Some(Arc::clone(definition)))?;
                input.set_documentation(update, Some(Arc::clone(&expander.documentation)))?;
                if let Some(builtin) = expander.builtin {
                    input.set_builtin(update, Some(builtin))?;
                }
            }
            input.set_generated_sources(update, package.cargo_generated_sources.clone())?;
        }
        let mut targets = Vec::new();
        for (krate, target) in self.targets() {
            targets.push(krate);
            let input = TargetInput::at(krate);
            input.set_root_path(
                update,
                NativeOsString::from_os_str(target.src_path.as_os_str()),
            )?;
            input.set_name(update, target.name.clone())?;
            input.set_kind(update, target.kind.clone())?;
            input.set_runnable_features(update, target.runnable_features.clone())?;
        }
        let workspace = WorkspaceInput::at(());
        workspace.set_root_dir(
            update,
            NativeOsString::from_os_str(self.workspace_root().as_os_str()),
        )?;
        workspace.set_targets(update, targets)?;
        workspace.set_target_cfg(update, self.target_cfg_options.clone())
    }

    /// Returns this workspace with sysroot crates modeled as ordinary packages.
    pub fn with_sysroot_sources(mut self, sources: Option<SysrootSources>) -> Self {
        if let Some(sources) = sources {
            self.add_sysroot_sources(sources);
        }
        self
    }

    /// Returns sysroot source roots that were previously injected into this metadata graph.
    pub fn sysroot_sources(&self) -> Option<SysrootSources> {
        self.sysroot_library_root()
            .and_then(SysrootSources::from_library_root)
    }

    fn sysroot_library_root(&self) -> Option<&Path> {
        self.sysroot_package(SysrootCrate::Core)?
            .root_dir()
            .parent()
    }

    /// Adds the complete modeled sysroot package set.
    ///
    /// `core`, `alloc`, and `std` remain ordinary compiler-provided roots for every target. The
    /// `proc_macro` root is target-specific and is attached later while DefMap builds the extern
    /// prelude; representing it as a normal Cargo dependency would leak it into sibling targets.
    pub fn add_sysroot_sources(&mut self, sources: SysrootSources) {
        if self
            .packages
            .iter()
            .any(|package| package.origin.is_sysroot())
        {
            return;
        }

        // Stable `rustc --print cfg` omits some flags used by core. For example, the
        // atomic_int! macro needs the bare load/store flag and AtomicU32 needs the
        // same flag with width "32". Keep these extra flags local to the sysroot.
        let mut sysroot_cfg = self.target_cfg_options.clone();
        for cfg in self.target_cfg_options.key_values() {
            // An atomic with primitive alignment supports loads and stores, even on
            // targets like thumbv6m where compare-and-swap isn't available.
            match cfg.key() {
                "target_has_atomic" => sysroot_cfg.insert_atom("target_has_atomic"),
                "target_has_atomic_primitive_alignment" | "target_has_atomic_load_store" => {}
                _ => continue,
            }
            sysroot_cfg.insert_atom("target_has_atomic_load_store");
            sysroot_cfg.insert_key_value("target_has_atomic_load_store", cfg.value());
        }

        let mut sysroot_packages = SysrootCrate::ALL
            .into_iter()
            .map(|krate| Self::build_sysroot_package(&sources, krate, sysroot_cfg.clone()))
            .collect::<Vec<_>>();

        for package in &mut self.packages {
            if package.origin.is_sysroot() {
                continue;
            }

            // These roots are implicit for every Rust target. `proc_macro` is intentionally
            // omitted here because only proc-macro targets receive that compiler-provided crate.
            for krate in [SysrootCrate::Core, SysrootCrate::Alloc, SysrootCrate::Std] {
                if package
                    .dependencies
                    .iter()
                    .any(|dependency| dependency.name() == krate.name())
                {
                    continue;
                }
                package
                    .dependencies
                    .push(PackageDependency::for_all_targets(
                        PackageId::sysroot(krate),
                        krate.name(),
                    ));
            }
        }

        self.packages.append(&mut sysroot_packages);
        self.rebuild_package_index();
    }

    fn build_sysroot_package(
        sources: &SysrootSources,
        krate: SysrootCrate,
        cfg_options: CfgOptions,
    ) -> Package {
        let dependencies = match krate {
            SysrootCrate::Core => Vec::new(),
            SysrootCrate::Alloc => vec![PackageDependency::normal(
                PackageId::sysroot(SysrootCrate::Core),
                "core",
            )],
            SysrootCrate::Std => vec![
                PackageDependency::normal(PackageId::sysroot(SysrootCrate::Core), "core"),
                PackageDependency::normal(PackageId::sysroot(SysrootCrate::Alloc), "alloc"),
            ],
            // The public proc_macro facade is a compiler-provided crate, but its source uses the
            // ordinary standard-library surface. Stop at these modeled roots instead of pulling
            // compiler-private bridge crates into the workspace graph.
            SysrootCrate::ProcMacro => vec![
                PackageDependency::normal(PackageId::sysroot(SysrootCrate::Core), "core"),
                PackageDependency::normal(PackageId::sysroot(SysrootCrate::Alloc), "alloc"),
                PackageDependency::normal(PackageId::sysroot(SysrootCrate::Std), "std"),
            ],
        };

        Package {
            id: PackageId::sysroot(krate),
            name: krate.name().to_string(),
            edition: RustEdition::Edition2024,
            origin: PackageOrigin::Sysroot(krate),
            is_workspace_member: false,
            manifest_path: sources.library_root().join(krate.name()).join("Cargo.toml"),
            cfg_options,
            declared_features: Vec::new(),
            cargo_generated_sources: None,
            proc_macro_expanders: Vec::new(),
            targets: vec![CargoTarget {
                name: krate.name().to_string(),
                kind: TargetKind::Lib,
                src_path: sources.crate_root(krate),
                required_features: Vec::new(),
                runnable_features: Vec::new(),
            }],
            dependencies,
        }
    }

    fn rebuild_package_index(&mut self) {
        self.package_by_id = Self::package_index(&self.packages);
    }

    fn package_index(packages: &[Package]) -> HashMap<PackageId, PackageSlot> {
        packages
            .iter()
            .enumerate()
            .map(|(idx, package)| (package.id.clone(), PackageSlot(idx)))
            .collect()
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    /// Returns Cargo's artifact directory for this metadata snapshot.
    ///
    /// The passive Cargo build-output scan prefers Cargo's separately reported build directory.
    /// This target directory and the conventional workspace-local `target` remain fallbacks for
    /// older Cargo metadata and historical command-line builds.
    pub fn cargo_target_dir(&self) -> &Path {
        &self.cargo_target_dir
    }

    /// Returns diagnostic totals from the passive scan performed while this snapshot was lowered.
    ///
    /// These values describe startup work and are deliberately excluded from semantic equality;
    /// the selected per-package generated sources are the part that can change analysis results.
    pub fn cargo_build_output_stats(&self) -> CargoBuildOutputScanStats {
        self.cargo_build_output_stats
    }

    /// Returns all known packages.
    pub fn packages(&self) -> &[Package] {
        &self.packages
    }

    /// Choose the candidate package for a canonical source path. Cargo attributes generated
    /// files to the package that produced them. For ordinary files the closest manifest wins,
    /// including when one package is nested inside another. The target's declarations still
    /// decide whether it actually owns the file.
    pub fn source_package(&self, source_path: &Path) -> Option<PackageSlot> {
        for (slot, package) in self.packages.iter().enumerate() {
            if let Some(sources) = &package.cargo_generated_sources
                && sources
                    .generated_files()
                    .iter()
                    .any(|file| file == source_path)
            {
                return Some(PackageSlot(slot));
            }
        }
        self.packages
            .iter()
            .enumerate()
            .filter(|(_, package)| source_path.starts_with(package.root_dir()))
            .max_by_key(|(_, package)| package.root_dir().components().count())
            .map(|(slot, _)| PackageSlot(slot))
    }

    /// All analyzed targets in package order, with the same identities used by workspace inputs.
    pub fn targets(&self) -> impl Iterator<Item = (CrateRef, &CargoTarget)> {
        (0..self.packages.len()).flat_map(move |slot| self.targets_for_package(PackageSlot(slot)))
    }

    /// Target slots follow the filtered Cargo order, including for non-workspace packages
    /// where only library targets are analyzed. Declaration collection uses these same identities.
    pub fn targets_for_package(
        &self,
        package: PackageSlot,
    ) -> impl Iterator<Item = (CrateRef, &CargoTarget)> {
        self.packages
            .get(package.0)
            .into_iter()
            .flat_map(move |metadata| {
                metadata
                    .analyzed_targets()
                    .enumerate()
                    .map(move |(index, target)| {
                        (
                            CrateRef {
                                package,
                                crate_id: CrateId(index),
                            },
                            target,
                        )
                    })
            })
    }

    pub fn target(&self, krate: CrateRef) -> Option<&CargoTarget> {
        self.packages
            .get(krate.package.0)?
            .analyzed_targets()
            .nth(krate.crate_id.0)
    }

    /// Returns one package by normalized package id.
    pub fn package(&self, package_id: &PackageId) -> Option<&Package> {
        self.packages.get(self.package_slot(package_id)?.0)
    }

    /// Returns the snapshot-local slot for one normalized package id.
    pub fn package_slot(&self, package_id: &PackageId) -> Option<PackageSlot> {
        self.package_by_id.get(package_id).copied()
    }

    /// Returns one compiler-provided package when sysroot sources were modeled.
    pub fn sysroot_package(&self, krate: SysrootCrate) -> Option<&Package> {
        self.package(&PackageId::sysroot(krate))
    }

    /// Iterates over packages that belong to the analyzed workspace.
    pub fn workspace_packages(&self) -> impl Iterator<Item = &Package> + '_ {
        self.packages
            .iter()
            .filter(|package| package.is_workspace_member)
    }

    /// Returns package slots that should be refreshed after one or more packages change.
    ///
    /// Source changes can alter the public surface of the changed package, so every reverse
    /// dependent must be rebuilt against the new graph. The closure is intentionally package-wide:
    /// it is coarse enough to stay predictable while avoiding whole-workspace rebuilds on normal
    /// source edits.
    pub fn reverse_dependency_closure(&self, roots: &[PackageId]) -> Vec<usize> {
        let mut affected_ids = roots.iter().cloned().collect::<HashSet<_>>();

        loop {
            let previous_len = affected_ids.len();

            for package in &self.packages {
                if affected_ids.contains(&package.id) {
                    continue;
                }

                if package
                    .dependencies
                    .iter()
                    .any(|dependency| affected_ids.contains(dependency.package_id()))
                {
                    affected_ids.insert(package.id.clone());
                }
            }

            if affected_ids.len() == previous_len {
                break;
            }
        }

        self.packages
            .iter()
            .enumerate()
            .filter_map(|(package_slot, package)| {
                affected_ids.contains(&package.id).then_some(package_slot)
            })
            .collect()
    }
}
