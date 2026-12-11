use serde::Deserialize;
use serde_json::Value;

use super::metadata::Database;

const STRING: &str = "::std::string::String";
const BYTES: &str = "::std::vec::Vec<u8>";

impl Database {
    /// Map the common types whose Rust representation is independent of Cargo
    /// features. For example, a PostgreSQL timestamp could be a `chrono` or
    /// `time` type, so it needs an explicit override here.
    pub(super) fn rust_type(self, type_info: &Value) -> Option<&'static str> {
        match self {
            Self::Sqlite => Self::sqlite_type(type_info.as_str()?),
            Self::Postgres => Self::postgres_type(type_info.as_str()?),
            Self::MySql => MySqlType::deserialize(type_info).ok()?.rust_type(),
        }
    }

    fn sqlite_type(name: &str) -> Option<&'static str> {
        Some(match name {
            "Bool" => "bool",
            "Int4" => "i32",
            "Integer" => "i64",
            "Float" => "f64",
            "Text" => STRING,
            "Blob" => BYTES,
            _ => return None,
        })
    }

    fn postgres_type(name: &str) -> Option<&'static str> {
        Some(match name {
            "Bool" => "bool",
            "Char" => "i8",
            "Int2" => "i16",
            "Int4" => "i32",
            "Int8" => "i64",
            "Float4" => "f32",
            "Float8" => "f64",
            "Text" | "Name" | "Bpchar" | "Varchar" | "Unknown" => STRING,
            "Bytea" => BYTES,
            "BoolArray" => "::std::vec::Vec<bool>",
            "Int2Array" => "::std::vec::Vec<i16>",
            "Int4Array" => "::std::vec::Vec<i32>",
            "Int8Array" => "::std::vec::Vec<i64>",
            "TextArray" | "NameArray" | "BpcharArray" | "VarcharArray" => {
                "::std::vec::Vec<::std::string::String>"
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
    fn rust_type(&self) -> Option<&'static str> {
        let has_flag = |flag| self.flags.split('|').any(|part| part.trim() == flag);
        let unsigned = has_flag("UNSIGNED");
        Some(match (self.kind, unsigned) {
            ("Tiny", true) => "u8",
            ("Tiny", false) => "i8",
            ("Short", true) => "u16",
            ("Short", false) => "i16",
            ("Long", true) => "u32",
            ("Long", false) => "i32",
            ("LongLong", true) => "u64",
            ("LongLong", false) => "i64",
            ("Float", _) => "f32",
            ("Double", _) => "f64",
            (
                "VarChar" | "String" | "VarString" | "Blob" | "TinyBlob" | "MediumBlob"
                | "LongBlob",
                _,
            ) => {
                if has_flag("BINARY") {
                    BYTES
                } else {
                    STRING
                }
            }
            ("Enum", _) if !has_flag("BINARY") => STRING,
            _ => return None,
        })
    }
}
