use proc_macro2::TokenStream;
use quote::quote;
use serde::Deserialize;
use serde_json::Value;

use super::metadata::Database;

impl Database {
    /// Map the common types whose Rust representation is independent of Cargo
    /// features. For example, a PostgreSQL timestamp could be a `chrono` or
    /// `time` type, so it needs an explicit override here.
    pub(super) fn rust_type(self, type_info: &Value) -> Option<TokenStream> {
        match self {
            Self::Sqlite => Self::sqlite_type(type_info.as_str()?),
            Self::Postgres => Self::postgres_type(type_info.as_str()?),
            Self::MySql => MySqlType::deserialize(type_info).ok()?.rust_type(),
        }
    }

    fn sqlite_type(name: &str) -> Option<TokenStream> {
        Some(match name {
            "Bool" => quote!(bool),
            "Int4" => quote!(i32),
            "Integer" => quote!(i64),
            "Float" => quote!(f64),
            "Text" => quote!(::std::string::String),
            "Blob" => quote!(::std::vec::Vec<u8>),
            _ => return None,
        })
    }

    fn postgres_type(name: &str) -> Option<TokenStream> {
        Some(match name {
            "Bool" => quote!(bool),
            "Char" => quote!(i8),
            "Int2" => quote!(i16),
            "Int4" => quote!(i32),
            "Int8" => quote!(i64),
            "Float4" => quote!(f32),
            "Float8" => quote!(f64),
            "Text" | "Name" | "Bpchar" | "Varchar" | "Unknown" => quote!(::std::string::String),
            "Bytea" => quote!(::std::vec::Vec<u8>),
            "BoolArray" => quote!(::std::vec::Vec<bool>),
            "Int2Array" => quote!(::std::vec::Vec<i16>),
            "Int4Array" => quote!(::std::vec::Vec<i32>),
            "Int8Array" => quote!(::std::vec::Vec<i64>),
            "TextArray" | "NameArray" | "BpcharArray" | "VarcharArray" => {
                quote!(::std::vec::Vec<::std::string::String>)
            }
            _ => return None,
        })
    }
}

#[derive(Deserialize)]
struct MySqlType<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    flags: &'a str,
}

impl MySqlType<'_> {
    fn rust_type(&self) -> Option<TokenStream> {
        let has_flag = |flag| self.flags.split('|').any(|part| part.trim() == flag);
        let unsigned = has_flag("UNSIGNED");
        Some(match (self.kind, unsigned) {
            ("Tiny", true) => quote!(u8),
            ("Tiny", false) => quote!(i8),
            ("Short", true) => quote!(u16),
            ("Short", false) => quote!(i16),
            ("Long", true) => quote!(u32),
            ("Long", false) => quote!(i32),
            ("LongLong", true) => quote!(u64),
            ("LongLong", false) => quote!(i64),
            ("Float", _) => quote!(f32),
            ("Double", _) => quote!(f64),
            (
                "VarChar" | "String" | "VarString" | "Blob" | "TinyBlob" | "MediumBlob"
                | "LongBlob",
                _,
            ) => {
                if has_flag("BINARY") {
                    quote!(::std::vec::Vec<u8>)
                } else {
                    quote!(::std::string::String)
                }
            }
            ("Enum", _) if !has_flag("BINARY") => quote!(::std::string::String),
            _ => return None,
        })
    }
}
