//! Collect and resolve one configured target at a time.

pub(crate) use self::{
    fixture::build_fixture_definitions,
    macro_source_files::{
        MacroSourceFileRequest, MacroSourceFileResolution, MacroSourceFileResolutions,
    },
    macros::ExpanderEvaluation,
};
pub use self::{
    imports::{
        ImportCollectionEnv, ImportCollectionOutput, ImportCollector, ModuleImportInput,
        ResolvedModuleImports,
    },
    macros::{
        AssociatedItemInput, AssociatedItemOwner, ExpandedAssociatedItems, MacroScopeData,
        MacroUseImport,
    },
    output::CrateBuildOutput,
    target::CrateDependencies,
};

mod collect;
mod crates;
mod fixture;
mod imports;
mod macro_source_files;
mod macros;
mod output;
mod plan;
mod resolution_env;
mod resolve;
mod target;
