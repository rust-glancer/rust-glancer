//! Compact item signatures retained by semantic IR.
//!
//! Item tree declarations preserve the whole syntax-shaped item header. Semantic IR usually needs
//! only the parts that participate in queries, so these types keep the hot declaration families
//! smaller without making downstream crates know about the storage tradeoff.

use rg_item_tree::{
    ConstItem, ExternAbi, FunctionItem, FunctionQualifiers, GenericParams, ParamItem,
    TypeAliasItem, TypeBound, TypeRef,
};
use rg_std::{MemorySize, Shrink};
use wincode::{SchemaRead, SchemaWrite};

/// Generic params in function/type-alias signatures.
///
/// Most Rust functions are not generic. Boxing only the non-empty case keeps `FunctionData`
/// compact while still preserving the exact syntax facts for signatures that need them.
#[derive(Debug, Clone, PartialEq, Eq, Default, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub(crate) enum SignatureGenerics {
    #[default]
    Empty,
    Present(Box<GenericParams>),
}

impl SignatureGenerics {
    fn from_params(params: &GenericParams) -> Self {
        if params.is_empty() {
            Self::Empty
        } else {
            Self::Present(Box::new(params.clone()))
        }
    }

    fn as_ref(&self) -> Option<&GenericParams> {
        match self {
            Self::Empty => None,
            Self::Present(params) => Some(params),
        }
    }
}

/// Function header facts used by semantic queries and LSP display.
#[derive(Debug, Clone, PartialEq, Eq, Default, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct FunctionSignature {
    pub(crate) generics: SignatureGenerics,
    pub(crate) params: Box<[ParamItem]>,
    pub(crate) ret_ty: Option<TypeRef>,
    pub(crate) qualifiers: FunctionQualifiers,
    extern_abi: Option<Box<ExternAbi>>,
    is_implicitly_unsafe: bool,
    pub(crate) has_body: bool,
}

impl FunctionSignature {
    pub fn from_item(item: &FunctionItem, foreign_abi: Option<&ExternAbi>) -> Self {
        let mut params = item.params.clone();
        Shrink::shrink_to_fit(&mut params);

        Self {
            generics: SignatureGenerics::from_params(&item.generics),
            params: params.into_boxed_slice(),
            ret_ty: item.ret_ty.clone(),
            qualifiers: item.qualifiers,
            extern_abi: item
                .extern_abi
                .as_deref()
                .or(foreign_abi)
                .cloned()
                .map(Box::new),
            is_implicitly_unsafe: foreign_abi.is_some() && !item.is_explicitly_safe,
            has_body: item.has_body,
        }
    }

    pub fn generics(&self) -> Option<&GenericParams> {
        self.generics.as_ref()
    }

    pub fn params(&self) -> &[ParamItem] {
        &self.params
    }

    pub fn ret_ty(&self) -> Option<&TypeRef> {
        self.ret_ty.as_ref()
    }

    pub fn qualifiers(&self) -> FunctionQualifiers {
        self.qualifiers
    }

    /// Whether calling the function requires `unsafe`, including the default in a foreign block.
    pub fn is_unsafe_to_call(&self) -> bool {
        self.qualifiers.is_unsafe || self.is_implicitly_unsafe
    }

    pub fn extern_abi(&self) -> Option<&str> {
        self.extern_abi.as_deref().map(ExternAbi::as_str)
    }

    /// Returns whether this declaration provides an implementation body.
    pub fn has_body(&self) -> bool {
        self.has_body
    }
}

/// Type alias header facts used by signature cursors and hovers.
#[derive(Debug, Clone, PartialEq, Eq, Default, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct TypeAliasSignature {
    pub(crate) generics: SignatureGenerics,
    pub(crate) bounds: Box<[TypeBound]>,
    pub(crate) aliased_ty: Option<TypeRef>,
}

impl TypeAliasSignature {
    pub fn from_item(item: &TypeAliasItem) -> Self {
        let mut bounds = item.bounds.clone();
        Shrink::shrink_to_fit(&mut bounds);

        Self {
            generics: SignatureGenerics::from_params(&item.generics),
            bounds: bounds.into_boxed_slice(),
            aliased_ty: item.aliased_ty.clone(),
        }
    }

    pub fn generics(&self) -> Option<&GenericParams> {
        self.generics.as_ref()
    }

    pub fn bounds(&self) -> &[TypeBound] {
        &self.bounds
    }

    pub fn aliased_ty(&self) -> Option<&TypeRef> {
        self.aliased_ty.as_ref()
    }
}

/// Const signature facts used by type cursors and hovers.
#[derive(Debug, Clone, PartialEq, Eq, Default, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct ConstSignature {
    pub(crate) ty: Option<TypeRef>,
    pub(crate) has_value: bool,
}

impl ConstSignature {
    pub fn from_item(item: &ConstItem) -> Self {
        Self {
            ty: item.ty.clone(),
            has_value: item.has_value,
        }
    }

    pub fn ty(&self) -> Option<&TypeRef> {
        self.ty.as_ref()
    }

    /// Returns whether this declaration provides a value after `=`.
    pub fn has_value(&self) -> bool {
        self.has_value
    }
}
