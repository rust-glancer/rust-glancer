//! Cargo configuration observed by semantic queries.
//!
//! These inputs change when the workspace configuration is refreshed. High durability lets
//! editor requests reuse work that depends only on Cargo facts; a configuration change still
//! invalidates that work.

use std::sync::Arc;

use ajika::InputInit;
use rg_builtin_proc_macros::BuiltinProcMacro;
use rg_cfg_eval::CfgOptions;
use rg_ir_model::{CrateRef, PackageSlot, ProcMacroKind};
use rg_proc_macro_expander::{ExpanderDefinition, ExpanderDocumentation};
use rg_std::NativeOsString;
use rg_text::{Name, RustEdition};
use wincode::{SchemaRead, SchemaWrite};

use crate::{CargoGeneratedSources, PackageOrigin, TargetKind};

#[ajika::input(key = PackageSlot, durability = High)]
pub struct PackageInput {
    edition: RustEdition,
    #[input(arc)]
    cfg: CfgOptions,
    name: String,
    /// The package directory, used to find data next to the caller's Cargo.toml.
    root_dir: NativeOsString,
    /// True if this package or any of its dependencies supplies a selected expander.
    /// Otherwise item collection can skip looking up potential macro attributes.
    expanders_in_dependencies: bool,
    origin: PackageOrigin,
    #[input(stamp = generated_sources_stamp)]
    generated_sources: Option<CargoGeneratedSources>,
}

/// A macro is looked up by its defining package and exported name, including through re-exports.
/// Tracking the absence of a rule lets a later installation invalidate exactly those callers.
#[ajika::input(key = (PackageSlot, ProcMacroKind, Name), durability = High)]
#[derive(Clone, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub struct ExpanderDefinitionInput {
    #[input(initialize = ExpanderDefinitionInput::missing)]
    definition: Option<Arc<ExpanderDefinition>>,
    #[input(initialize = ExpanderDefinitionInput::missing)]
    documentation: Option<Arc<ExpanderDocumentation>>,
    #[input(initialize = ExpanderDefinitionInput::missing)]
    builtin: Option<BuiltinProcMacro>,
}

impl ExpanderDefinitionInput {
    fn missing<T>(
        _: &(PackageSlot, ProcMacroKind, Name),
        _: &dyn InputInit,
    ) -> ajika::Result<Option<T>> {
        Ok(None)
    }
}

#[ajika::input(key = (), durability = High)]
pub struct WorkspaceInput {
    root_dir: NativeOsString,
    #[input(arc)]
    target_cfg: CfgOptions,
    /// Analyzed targets in package/target order.
    #[input(arc)]
    targets: Vec<CrateRef>,
}

#[ajika::input(key = CrateRef, durability = High)]
pub struct TargetInput {
    root_path: NativeOsString,
    name: String,
    kind: TargetKind,
    runnable_features: Vec<String>,
}

fn generated_sources_stamp(sources: &Option<CargoGeneratedSources>) -> ajika::Result<ajika::Stamp> {
    match sources {
        Some(sources) => sources.stamp(),
        None => Ok(ajika::Stamp::of(&[])),
    }
}
