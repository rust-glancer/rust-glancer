//! Syntax-level declaration facts stored in item trees.
//!
//! These types preserve what the user wrote in signatures and item headers. Name resolution,
//! type solving, and semantic ownership are left to later IR layers.

use std::fmt;

use rg_cfg_eval::CfgPredicate;
use rg_ir_model::{FieldKey, Mutability, ProcMacroKind, SourceId};
use rg_std::{MemorySize, Shrink};
use rg_text::Name;
use wincode::{SchemaRead, SchemaWrite};

use super::{
    ConstExpr, DeriveAttrs, Documentation, ItemTreeId, TypeBound, TypeRef, UserFacingAttrs,
    VisibilityLevel,
};

/// Generic parameters as they were written on one item declaration.
///
/// Lifetimes form a separate leading group. Type and const parameters share one list because they
/// can interleave: `struct Buffer<T, const N: usize, U>` must retain the order `T, N, U`. Splitting
/// them into separate type and const lists would lose the positional order later used by
/// `Buffer<Key, 16, Value>`.
#[derive(Debug, Clone, PartialEq, Eq, Default, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct GenericParams {
    pub lifetimes: Vec<LifetimeParamData>,
    pub type_or_consts: Vec<TypeOrConstParamData>,
    pub where_predicates: Vec<WherePredicate>,
}

impl GenericParams {
    /// Iterates type parameter names in declaration order.
    pub fn type_param_names(&self) -> impl Iterator<Item = &Name> {
        self.types().map(|param| &param.name)
    }

    pub fn types(&self) -> impl DoubleEndedIterator<Item = &TypeParamData> {
        self.type_or_consts.iter().filter_map(|param| match param {
            TypeOrConstParamData::Type(param) => Some(param),
            TypeOrConstParamData::Const(_) => None,
        })
    }

    pub fn consts(&self) -> impl DoubleEndedIterator<Item = &ConstParamData> {
        self.type_or_consts.iter().filter_map(|param| match param {
            TypeOrConstParamData::Type(_) => None,
            TypeOrConstParamData::Const(param) => Some(param),
        })
    }

    pub fn push_type(&mut self, param: TypeParamData) {
        self.type_or_consts.push(TypeOrConstParamData::Type(param));
    }

    pub fn push_const(&mut self, param: ConstParamData) {
        self.type_or_consts.push(TypeOrConstParamData::Const(param));
    }

    pub fn is_empty(&self) -> bool {
        self.lifetimes.is_empty()
            && self.type_or_consts.is_empty()
            && self.where_predicates.is_empty()
    }
}

impl fmt::Display for GenericParams {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut params = Vec::new();

        params.extend(self.lifetimes.iter().map(|param| {
            if param.bounds.is_empty() {
                param.name.to_string()
            } else {
                format!(
                    "{}: {}",
                    param.name,
                    param
                        .bounds
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(" + ")
                )
            }
        }));
        params.extend(self.type_or_consts.iter().map(|param| match param {
            TypeOrConstParamData::Type(param) => {
                let mut text = param.name.to_string();
                if !param.bounds.is_empty() {
                    text.push_str(": ");
                    text.push_str(
                        &param
                            .bounds
                            .iter()
                            .map(ToString::to_string)
                            .collect::<Vec<_>>()
                            .join(" + "),
                    );
                }
                if let Some(default) = &param.default {
                    text.push_str(" = ");
                    text.push_str(&default.to_string());
                }
                text
            }
            TypeOrConstParamData::Const(param) => {
                let mut text = format!("const {}", param.name);
                if let Some(ty) = &param.ty {
                    text.push_str(": ");
                    text.push_str(&ty.to_string());
                }
                if let Some(default) = &param.default {
                    text.push_str(" = ");
                    text.push_str(default.as_str());
                }
                text
            }
        }));

        if !params.is_empty() {
            write!(f, "<{}>", params.join(", "))?;
        }

        if !self.where_predicates.is_empty() {
            write!(f, " where ")?;
            for (idx, predicate) in self.where_predicates.iter().enumerate() {
                if idx > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{predicate}")?;
            }
        }

        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct LifetimeParamData {
    pub name: Name,
    pub bounds: Vec<Name>,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct TypeParamData {
    pub name: Name,
    pub bounds: Vec<TypeBound>,
    pub default: Option<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ConstParamData {
    pub name: Name,
    pub ty: Option<TypeRef>,
    #[wincode(with = "rg_wincode_utils::WincodeDynamic<Option<ConstExpr>>")]
    pub default: Option<ConstExpr>,
}

/// Type and const parameters in their shared source declaration order.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub enum TypeOrConstParamData {
    Type(TypeParamData),
    Const(ConstParamData),
}

/// Where-clause predicate that can affect later signature resolution.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub enum WherePredicate {
    Type { ty: TypeRef, bounds: Vec<TypeBound> },
    Lifetime { lifetime: Name, bounds: Vec<Name> },
    Unsupported(String),
}

impl WherePredicate {
    fn write_bound_list(
        f: &mut fmt::Formatter<'_>,
        subject: &str,
        bounds: &[TypeBound],
    ) -> fmt::Result {
        write!(f, "{subject}")?;
        if !bounds.is_empty() {
            write!(f, ": ")?;
            for (idx, bound) in bounds.iter().enumerate() {
                if idx > 0 {
                    write!(f, " + ")?;
                }
                write!(f, "{bound}")?;
            }
        }
        Ok(())
    }
}

impl fmt::Display for WherePredicate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Type { ty, bounds } => Self::write_bound_list(f, &ty.to_string(), bounds),
            Self::Lifetime { lifetime, bounds } => {
                write!(f, "{lifetime}: ")?;
                for (index, bound) in bounds.iter().enumerate() {
                    if index > 0 {
                        write!(f, " + ")?;
                    }
                    write!(f, "{bound}")?;
                }
                Ok(())
            }
            Self::Unsupported(text) => write!(f, "<unsupported:{text}>"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct FunctionItem {
    pub generics: GenericParams,
    pub params: Vec<ParamItem>,
    pub ret_ty: Option<TypeRef>,
    pub qualifiers: FunctionQualifiers,
    pub extern_abi: Option<Box<ExternAbi>>,
    /// Whether the declaration is written `safe fn` inside a foreign block.
    pub is_explicitly_safe: bool,
    /// Whether the declaration has a body instead of ending with `;`.
    ///
    /// Trait completion uses this bit to distinguish required methods from overridable defaults
    /// without retaining the body syntax in the item tree.
    pub has_body: bool,
    /// Export attributes in source order. Only the target knows which conditions are active.
    pub proc_macro_exports: Vec<ProcMacroExport>,
}

/// One foreign declaration block and the item-tree nodes declared directly inside it.
///
/// The children keep ordinary function, static, type-alias, and macro-call payloads. Retaining the
/// block as their owner lets name resolution expose supported declarations in the surrounding
/// scope without erasing the ABI boundary needed by later foreign-item semantics.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ExternBlockItem {
    /// Direct child declarations in source order.
    pub items: Vec<ItemTreeId>,
    pub abi: ExternAbi,
    /// Whether the block was written as `unsafe extern ...`.
    pub is_unsafe: bool,
}

/// ABI string literal, including the quotes. Bare `extern` uses `"C"`.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ExternAbi(pub(crate) String);

impl ExternAbi {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for ExternAbi {
    fn default() -> Self {
        Self("\"C\"".to_owned())
    }
}

/// Macro-namespace export declared by an attribute on a function-shaped item.
///
/// The exported name can differ from the implementation function for
/// `#[proc_macro_derive(Name)]`. Item-tree lowering retains both by keeping this record on the
/// ordinary [`FunctionItem`]; DefMap later allocates a separate macro definition linked to that
/// function's local identity.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ProcMacroExport {
    /// Names of derive helper attributes. For `#[proc_macro_derive(Error, attributes(from))]`,
    /// this contains `from`, which can be used as `#[from]` on a field.
    pub helper_attrs: Vec<Name>,
    pub name: Name,
    pub kind: ProcMacroKind,
    /// The `cfg_attr` condition guarding this export. A direct attribute has no condition.
    pub predicate: Option<CfgPredicate>,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, SchemaRead, SchemaWrite, MemorySize, Shrink,
)]
#[shrink(leaf)]
pub struct FunctionQualifiers {
    pub is_async: bool,
    pub is_const: bool,
    pub is_unsafe: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ParamItem {
    pub pat: String,
    pub ty: Option<TypeRef>,
    pub kind: ParamKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum ParamKind {
    SelfParam(SelfParamKind),
    Normal,
    Variadic,
}

/// Receiver form written by a function's self parameter.
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum SelfParamKind {
    Value,
    Reference { mutability: rg_ir_model::Mutability },
    Explicit,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct StructItem {
    pub generics: GenericParams,
    pub fields: FieldList,
    pub derives: DeriveAttrs,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct UnionItem {
    pub generics: GenericParams,
    pub fields: Vec<FieldItem>,
    pub derives: DeriveAttrs,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct EnumItem {
    pub generics: GenericParams,
    pub variants: Vec<EnumVariantItem>,
    pub derives: DeriveAttrs,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct EnumVariantItem {
    pub name: Name,
    pub location: SourceId,
    pub name_location: SourceId,
    pub docs: Option<Documentation>,
    pub user_facing_attrs: UserFacingAttrs,
    pub fields: FieldList,
}

/// Field shape shared by structs and enum variants.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub enum FieldList {
    Named(Vec<FieldItem>),
    Tuple(Vec<FieldItem>),
    Unit,
}

impl FieldList {
    pub fn fields(&self) -> &[FieldItem] {
        match self {
            Self::Named(fields) | Self::Tuple(fields) => fields,
            Self::Unit => &[],
        }
    }

    /// Whether this shape introduces a constructor in the value namespace.
    ///
    /// Record-shaped structs and variants are named only through the type namespace. Tuple and
    /// unit shapes additionally provide a callable or bare value constructor.
    pub fn has_value_constructor(&self) -> bool {
        matches!(self, Self::Tuple(_) | Self::Unit)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct FieldItem {
    pub user_facing_attrs: UserFacingAttrs,
    pub key: Option<FieldKey>,
    pub visibility: VisibilityLevel,
    pub ty: TypeRef,
    pub location: SourceId,
    pub docs: Option<Documentation>,
}

impl FieldItem {
    /// Returns the user-visible declaration label for this field's key, if one was parsed.
    pub fn key_declaration_label(&self) -> Option<String> {
        self.key.as_ref().map(FieldKey::declaration_label)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct TraitItem {
    pub generics: GenericParams,
    pub super_traits: Vec<TypeBound>,
    pub items: Vec<ItemTreeId>,
    pub is_unsafe: bool,
    pub is_auto: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum ImplPolarity {
    Positive,
    Negative,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ImplItem {
    pub generics: GenericParams,
    pub trait_ref: Option<TypeRef>,
    pub self_ty: TypeRef,
    pub items: Vec<ItemTreeId>,
    pub is_unsafe: bool,
    pub polarity: ImplPolarity,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct TypeAliasItem {
    pub generics: GenericParams,
    pub bounds: Vec<TypeBound>,
    pub aliased_ty: Option<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ConstItem {
    pub generics: GenericParams,
    pub ty: Option<TypeRef>,
    /// Whether the declaration uses an explicit `_` in place of a name.
    pub is_unnamed: bool,
    /// Whether the declaration supplies a value after `=`.
    pub has_value: bool,
    /// One occurrence for the initializer. Its contents belong to body and source storage.
    pub initializer_location: Option<SourceId>,
}

#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct StaticItem {
    pub ty: Option<TypeRef>,
    pub mutability: Mutability,
    /// One occurrence for the initializer. Its contents belong to body and source storage.
    pub initializer_location: Option<SourceId>,
}
