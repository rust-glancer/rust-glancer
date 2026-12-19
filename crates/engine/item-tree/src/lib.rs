//! Declarations and their source locations before name resolution.
//!
//! For a function marked `#[proc_macro_derive(Error)]`, the item tree records both
//! the function and the exported name `Error`. DefMap uses those facts when it builds
//! module scopes. Queries that need to point back to the file can read the separate
//! source locations for the same declarations.

pub use rg_cfg_eval::{CfgExpr, CfgGate, CfgPredicate};
pub use rg_ir_model::{FieldKey, Mutability};
pub use rg_text::Name;

pub use self::{
    discovery::{TargetSources, TestModules, target_sources, test_modules},
    file_tree::{FileTree, ItemTrees},
    item::{
        BuiltinDeriveKind, BuiltinMacroItem, BuiltinMacroKind, CfgAttrMacroUse, CfgSelectArmItem,
        CfgSelectArmPayload, ConstExpr, ConstExprData, ConstItem, ConstParamData, DeriveAttrs,
        DeriveMacroCall, DerivePath, Documentation, DocumentationPlacement, DocumentationSource,
        EnumItem, EnumVariantItem, ExternAbi, ExternBlockItem, ExternCrateItem, FieldItem,
        FieldList, FromAst, FunctionItem, FunctionQualifiers, GenericArg, GenericParams, ImplItem,
        ImplPolarity, ImportAlias, IncludePathExpression, InnerDocs, ItemKind, ItemNode, ItemTag,
        ItemTreeId, ItemTreeRef, LangItem, LifetimeParamData, MacroAttribute, MacroCallContext,
        MacroCallInput, MacroCallItem, MacroDefAst, MacroDefContext, MacroDefinitionAttrs,
        MacroDefinitionItem, MacroRulesAst, MacroRulesContext, MacroUseAttr, MacroUseSelector,
        MaybeFromAst, ModuleItem, ModuleSource, OuterDocs, ParamItem, ParamKind, PatternTypeRef,
        ProcMacroExport, SelfParamKind, StaticItem, StructItem, TraitBoundModifier, TraitItem,
        TypeAliasItem, TypeBound, TypeBoundListDisplay, TypeNameFormatter, TypeOrConstParamData,
        TypeParamData, TypePath, TypePathAnchor, TypePathSegment, TypeRef, TypeRefDisplay,
        UnionItem, UseImport, UseImportKind, UseItem, UsePath, UsePathSegment, UsePathSegmentKind,
        UserFacingAttrs, VisibilityLevel, WherePredicate,
    },
    lower_item::{ItemLowering, ItemMacroSpans, LoweredItem},
    query::{FileDeclarations, expander_input, file_declaration_sources, file_declarations},
    source::{
        DeclarationSourceBuilder, DeclarationSourceStore, ExpandedItemSyntax, NoSource,
        RecordSource, SourceLocations, SourceRole, TypeSource, dollar_crate_from_span,
        initializer_preview,
    },
};

mod discovery;
mod file_tree;
mod item;
mod lower;
mod lower_item;
mod query;
mod source;
#[doc(hidden)]
pub mod testonly;
#[cfg(test)]
mod tests;
