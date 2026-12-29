// SPDX-License-Identifier: (MIT OR Apache-2.0)
//! Output types for `rask describe`.

use serde::Serialize;

/// Complete module description.
#[derive(Debug, Serialize)]
pub struct ModuleDescription {
    pub version: u32,
    pub module: String,
    pub file: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub imports: Vec<ImportDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub types: Vec<StructDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub enums: Vec<EnumDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub interfaces: Vec<InterfaceDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub functions: Vec<FunctionDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub constants: Vec<ConstantDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub externs: Vec<ExternDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<AliasDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unions: Vec<UnionDesc>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub exports: Vec<ExportDesc>,
}

/// Function or method description.
#[derive(Debug, Serialize)]
pub struct FunctionDesc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub public: bool,
    pub params: Vec<ParamDesc>,
    pub returns: ReturnsDesc,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub self_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_params: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attrs: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#unsafe: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comptime: Option<bool>,
}

/// Function parameter.
#[derive(Debug, Serialize)]
pub struct ParamDesc {
    pub name: String,
    #[serde(rename = "type")]
    pub type_str: String,
    pub mode: String,
    /// The default value as written: `timeout: Duration = 30.seconds()`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
}

/// Return type, split into ok/err for Result types.
#[derive(Debug, Serialize)]
pub struct ReturnsDesc {
    pub ok: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub err: Option<String>,
}

/// Struct type description.
#[derive(Debug, Serialize)]
pub struct StructDesc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub public: bool,
    /// Set when this entry is an `extend` block on a type the file doesn't
    /// declare publicly — a primitive (`extend char`), a package-visible
    /// container (`struct math { }`), or a type from another file. The methods
    /// are surface either way; the container just isn't a public struct here.
    /// Omitted otherwise (S3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extended: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_params: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attrs: Option<Vec<String>>,
    /// Interfaces the type conforms to, from `T implements I` blocks, each as
    /// written with its `where` condition: `Displayable where T: Displayable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implements: Option<Vec<String>>,
    /// Set when the struct has fields this listing leaves out: it can't be
    /// built from a literal outside its package (struct.modules/SV3).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hidden_fields: Option<bool>,
    pub fields: Vec<FieldDesc>,
    pub methods: Vec<FunctionDesc>,
}

/// Struct/variant field.
#[derive(Debug, Serialize)]
pub struct FieldDesc {
    pub name: String,
    #[serde(rename = "type")]
    pub type_str: String,
    pub public: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    /// The default value, as `rask fmt` writes it: `port: i32 = 8080`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Field annotations: `rename("port_number")`, `no_serialize`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attrs: Option<Vec<String>>,
}

/// Enum type description.
#[derive(Debug, Serialize)]
pub struct EnumDesc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub public: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_params: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attrs: Option<Vec<String>>,
    /// Interfaces the type conforms to, from `T implements I` blocks, each as
    /// written with its `where` condition: `Displayable where T: Displayable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implements: Option<Vec<String>>,
    /// The backing integer type, `u8` in `enum Flag: u8` (type.enums/E14).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub backing: Option<String>,
    pub variants: Vec<VariantDesc>,
    pub methods: Vec<FunctionDesc>,
}

/// Enum variant.
#[derive(Debug, Serialize)]
pub struct VariantDesc {
    pub name: String,
    pub fields: Vec<FieldDesc>,
    /// An explicit value, `Top = 0x80` (type.enums/E15).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<i128>,
}

/// Interface description.
#[derive(Debug, Serialize)]
pub struct InterfaceDesc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub public: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_params: Option<Vec<String>>,
    /// Super-interfaces: `interface Ordered: Equal`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extends: Option<Vec<String>>,
    /// Associated types as written: `type Out: Comparable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub assoc_types: Option<Vec<String>>,
    /// `duck interface`: matched by shape, not by `implements`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duck: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#unsafe: Option<bool>,
    pub methods: Vec<FunctionDesc>,
}

/// `type Meters = f64` (nominal) or `type alias Bytes = Vec<u8>`.
#[derive(Debug, Serialize)]
pub struct AliasDesc {
    pub name: String,
    pub public: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub type_params: Option<Vec<String>>,
    #[serde(rename = "type")]
    pub type_str: String,
    /// True for `type alias` (transparent); false for a nominal `type`.
    pub transparent: bool,
    /// `type Id = i64 implements Equal, Hashable`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub implements: Option<Vec<String>>,
}

/// A C-layout union.
#[derive(Debug, Serialize)]
pub struct UnionDesc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub public: bool,
    pub fields: Vec<FieldDesc>,
}

/// A re-export: `export internal.Parser as P`.
#[derive(Debug, Serialize)]
pub struct ExportDesc {
    pub path: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alias: Option<String>,
}

/// Import declaration.
#[derive(Debug, Serialize)]
pub struct ImportDesc {
    pub path: Vec<String>,
    pub alias: Option<String>,
    pub is_glob: bool,
    pub is_lazy: bool,
}

/// Top-level constant.
#[derive(Debug, Serialize)]
pub struct ConstantDesc {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub type_str: Option<String>,
    pub public: bool,
    /// The value, when the source writes it as a literal.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,    /// Where the value's expression sits in its file, so a caller holding
    /// the checked program can ask the type of an unannotated constant.
    #[serde(skip)]
    pub init_span: (usize, usize),
}

/// External function declaration.
#[derive(Debug, Serialize)]
pub struct ExternDesc {
    pub abi: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub doc: Option<String>,
    pub params: Vec<ParamDesc>,
    pub returns: ReturnsDesc,
}

/// Options for describe output.
pub struct DescribeOpts {
    pub show_all: bool,
}
