//! Item names, imports, and item-macro expansion for modules and body-local declarations.
//!
//! The name model has three levels:
//! - `NameBinding` selects one definition in one namespace, together with visibility and source
//!   facts used for imports and presentation.
//! - `NameBindings` groups the type/value/macro answers for one spelling. `NameBindingsView`
//!   lets lookup read the same answers during construction and after freezing.
//! - `ItemScope` maps spellings to those bindings and keeps traits imported as `_` separately.
//!
//! Collection builds item scopes from declarations, imports, and macro output. `ImportCollector`
//! adds import answers to mutable tables; `NameResolver` reads names and paths through an
//! environment that can expose either those tables or frozen DefMaps. Lexical variable bindings
//! and type-dependent lookup belong to later Body IR and type analysis.
//!
//! Construction starts at `CrateData::build_target`. Body macro expansion has a separate entry
//! point, `BodyMacroExpander`, which reads frozen definitions and returns syntax for body lowering
//! or source queries without changing the saved item scopes.

pub(crate) use self::build::MacroSourceFileRequest;
pub use self::{
    binding::{NameBinding, NameBindingProvenance, Namespace, NamespaceSet, PerNs, Visibility},
    body_macros::{
        BodyMacroCallOrigin, BodyMacroCallSite, BodyMacroExpander, BodyMacroExpansionOutcome,
        BodyMacroExpansionScope, BodyMacroExpansionState, BodyMacroExprExpansion,
        BodyMacroExprExpansionOutcome, BodyMacroPatExpansionOutcome, BodyMacroStmtExpansionOutcome,
        BodyMacroSyntaxExpansion, BodyMacroTypeExpansionOutcome, CopiedArgumentFragments,
        ExpandedBodyMacro,
    },
    build::{
        AssociatedItemInput, AssociatedItemOwner, CrateBuildOutput, CrateDependencies,
        ExpandedAssociatedItems, ImportCollectionEnv, ImportCollectionOutput, ImportCollector,
        MacroScopeData, MacroUseImport, ModuleImportInput, ResolvedModuleImports,
    },
    import::{ImportBinding, ImportData, ImportKind, ImportPath},
    item_scope::{ImportableScope, ItemScope, ItemScopeBuilder, NameBindings, NameBindingsView},
    local::{
        LocalDefData, LocalDefKind, LocalEnumVariantData, LocalEnumVariantEntry, LocalImplData,
    },
    macro_copies::{MacroCopyCoverage, MacroCopyRef, MacroExpansionRef},
    macro_definition::{
        MacroDefinitionData, MacroDefinitionKind, MacroDefinitionPayload, MacroDefinitionView,
    },
    map::{DefMap, DefMapBuilder, DefMapView, StoredDefMap},
    module::{
        ModuleBuilder, ModuleData, ModuleDocumentation, ModuleFileSelection, ModuleOrigin,
        ModuleResolutionView,
    },
    package::{CrateData, CrateMetadata, MacroExpansionLimitGroup, MacroExpansionLimitReport},
    profile::profile_descriptors,
    query::{
        CrateDefMapReader, CrateDefinitionSource, CrateResolutionEnv, DefMapQuery, DefMapSource,
        DefinitionReader, GlobImportSource, MacroDefinitionEnv, NameResolutionEnv, NameResolver,
        ResolvePathResult,
    },
    source::{
        AttributeExpression, BodyItemSourceRef, ExpanderInputNote, ExpanderRead,
        ExpanderReadTarget, FunctionAttributeInputs, GeneratedBodySyntax,
        GeneratedExpansionLocations, GeneratedItemRef, GeneratedItemStore, GeneratedLocation,
        GeneratedLocations, GeneratedSourceId, GeneratedSourceStore, GeneratedSourceStoreId,
        ItemMacroCopySource, ItemSource, ItemSourceKind, SourceOccurrenceLocation,
    },
    visible::{VisibleScopeDef, VisibleScopeDefs, VisibleScopeOrigin},
};

mod binding;
mod body_macros;
mod build;
mod expander;
mod import;
mod item_scope;
mod local;
mod macro_copies;
mod macro_definition;
mod map;
mod module;
mod package;
mod profile;
mod query;
mod source;
#[doc(hidden)]
pub mod testonly;
#[cfg(test)]
mod tests;
mod visible;
