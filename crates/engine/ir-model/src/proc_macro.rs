use rg_std::{MemorySize, Shrink};
use wincode::{SchemaRead, SchemaWrite};

/// Rust syntax family accepted by one procedural macro export.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    SchemaRead,
    SchemaWrite,
    MemorySize,
    Shrink,
)]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum ProcMacroKind {
    /// `name!(...)`.
    FunctionLike,
    /// `#[name]` or `#[name(...)]`.
    Attribute,
    /// `#[derive(Name)]`.
    Derive,
}

impl TryFrom<&str> for ProcMacroKind {
    type Error = UnknownProcMacroKind;

    fn try_from(name: &str) -> Result<Self, Self::Error> {
        match name {
            "derive" => Ok(Self::Derive),
            "attribute" => Ok(Self::Attribute),
            "function" | "function-like" => Ok(Self::FunctionLike),
            _ => Err(UnknownProcMacroKind(name.to_owned())),
        }
    }
}

#[derive(Debug, derive_more::Display)]
#[display("unknown macro kind {_0}")]
pub struct UnknownProcMacroKind(String);

impl std::error::Error for UnknownProcMacroKind {}
