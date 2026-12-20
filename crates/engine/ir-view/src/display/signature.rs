//! Declaration text for presentation and for code we insert into the user's source.
//!
//! Hover and completion details present declarations for reading, so previews can be compact or
//! omit members. Trait-member completion and the "Implement missing trait members" code action
//! also use this renderer to produce Rust that goes into the user's impl. Those entry points apply
//! the impl's substitutions and use `TypeRenderer`'s insertion context to preserve trait paths and
//! render matching associated types as `Self::Assoc`.
//!
//! Every canonical name passes through `SyntaxRenderer` for the use-site edition. This renderer
//! stays syntactic rather than reconstructing rustc-perfect signatures.

use std::{fmt::Write as _, ops::Range};

use anyhow::Context as _;
use rg_body_ir::BindingData;
use rg_ir_model::Mutability;
use rg_item_tree::{
    EnumVariantItem, FieldItem, FieldList, GenericParams, ParamItem, ParamKind,
    TypeOrConstParamData, TypeRef, VisibilityLevel, WherePredicate,
};
use rg_semantic_ir::{
    ConstData, EnumData, FieldData, FunctionData, FunctionSignature, ItemStoreQuery, StaticData,
    StructData, TraitData, TypeAliasData, UnionData,
};
use rg_text::RustEdition;
use rg_ty::{
    ClosureTy, ConstructorRef, FnDefRef, Substitution, TraitApplication, Ty,
    signature::{CallableSignature, SemanticSignatureQuery},
};

use crate::{
    IndexedViewDb,
    display::{syntax::SyntaxRenderer, ty_label::TypeRenderer},
    member::{MemberEnumVariantField, MemberField, MemberFunction},
    ty::IndexedType,
};

const MEMBER_PREVIEW_LIMIT: usize = 5;

/// The signature label and byte ranges of the parameters written at the call site.
pub struct CallSignature {
    pub label: String,
    pub parameters: Vec<Range<usize>>,
}

/// Renders declaration previews and signatures for members we insert, using one Rust edition.
#[derive(Debug, Clone, Copy)]
pub struct SignatureRenderer {
    syntax: SyntaxRenderer,
}

impl SignatureRenderer {
    pub fn new(edition: RustEdition) -> Self {
        Self {
            syntax: SyntaxRenderer::new(edition),
        }
    }

    /// Render a struct signature.
    pub fn struct_signature(&self, data: &StructData) -> String {
        let header = format!(
            "{}struct {}{}{}",
            Self::visibility_prefix(&data.visibility),
            self.syntax.identifier(&data.name),
            self.generic_params(&data.generics),
            self.where_clause(&data.generics)
        );
        self.item_with_fields(header, &data.fields)
    }

    /// Render a union signature.
    pub fn union_signature(&self, data: &UnionData) -> String {
        let header = format!(
            "{}union {}{}{}",
            Self::visibility_prefix(&data.visibility),
            self.syntax.identifier(&data.name),
            self.generic_params(&data.generics),
            self.where_clause(&data.generics)
        );
        self.item_with_record_fields(header, &data.fields)
    }

    /// Render an enum signature.
    pub fn enum_signature(&self, data: &EnumData) -> String {
        let header = format!(
            "{}enum {}{}{}",
            Self::visibility_prefix(&data.visibility),
            self.syntax.identifier(&data.name),
            self.generic_params(&data.generics),
            self.where_clause(&data.generics)
        );
        if data.variants.is_empty() {
            return format!("{header} {{}}");
        }

        Self::format_block(
            header,
            data.variants
                .iter()
                .map(|variant| self.enum_variant_signature(variant)),
        )
    }

    /// Render a trait signature.
    pub fn trait_signature(&self, data: &TraitData) -> String {
        let unsafe_prefix = if data.is_unsafe { "unsafe " } else { "" };
        let auto_prefix = if data.is_auto { "auto " } else { "" };
        let super_traits = if data.super_traits.is_empty() {
            String::new()
        } else {
            format!(": {}", self.syntax.type_bounds(&data.super_traits))
        };
        format!(
            "{}{unsafe_prefix}{auto_prefix}trait {}{}{}{}",
            Self::visibility_prefix(&data.visibility),
            self.syntax.identifier(&data.name),
            self.generic_params(&data.generics),
            super_traits,
            self.where_clause(&data.generics)
        )
    }

    /// Render a function or method signature.
    pub fn function_signature(&self, data: &FunctionData) -> String {
        self.render_function_signature(data, |_, _| {})
    }

    /// Render the method signature that completion or a code action inserts into the user's impl.
    /// Apply the impl's trait arguments before choosing names for that destination.
    ///
    /// ```text
    /// trait Service<T> {
    ///     type Output;
    ///     fn handle(&self, value: T) -> Self::Output;
    /// }
    ///
    /// impl Service<u8> for Worker {
    ///     // Signature we insert:
    ///     fn handle(&self, value: u8) -> Self::Output
    /// }
    /// ```
    ///
    /// Method-owned generic names are retained, but declaration bounds are omitted: a trait impl
    /// inherits those bounds from the trait, and omitting them avoids re-emitting parent-trait
    /// parameters before they have been substituted into syntax-shaped predicates.
    pub(crate) fn trait_impl_function_signature(
        &self,
        db: &IndexedViewDb<'_>,
        data: &FunctionData,
        semantic: &CallableSignature,
        substitution: &Substitution,
        application: &TraitApplication,
    ) -> anyhow::Result<String> {
        let mut signature = String::new();
        Self::write_function_prefix(&mut signature, &data.signature);
        write!(signature, " {}", self.syntax.identifier(&data.name))
            .expect("string writes should not fail");
        self.write_trait_impl_generic_params(&mut signature, data.signature.generics());
        signature.push('(');

        let types = TypeRenderer::new(db, self.syntax.edition());
        let mut params = Vec::with_capacity(data.signature.params().len());
        for (index, param) in data.signature.params().iter().enumerate() {
            if param.ty.is_none() {
                params.push(param.pat.clone());
                continue;
            }
            let rendered_ty = semantic
                .params
                .get(index)
                .map(|ty| substitution.apply(ty))
                .map(|ty| types.render_trait_impl_ty(&ty, application))
                .transpose()
                .context("render trait method parameter type")?
                .flatten()
                .unwrap_or_else(|| "_".to_string());
            params.push(format!("{}: {rendered_ty}", param.pat));
        }
        signature.push_str(&params.join(", "));
        signature.push(')');

        if data.signature.ret_ty().is_some() {
            let ret = substitution.apply(semantic.body_output());
            let ret = types
                .render_trait_impl_ty(&ret, application)
                .context("render trait method return type")?
                .unwrap_or_else(|| "_".to_string());
            signature.push_str(" -> ");
            signature.push_str(&ret);
        }
        Ok(signature)
    }

    /// Render the declaration prefix before an associated type implementation's selected value.
    pub(crate) fn trait_impl_type_alias_prefix(&self, data: &TypeAliasData) -> String {
        let mut prefix = String::from("type ");
        write!(prefix, "{}", self.syntax.identifier(&data.name))
            .expect("string writes should not fail");
        self.write_trait_impl_generic_params(&mut prefix, data.signature.generics());
        prefix
    }

    /// Render an associated const implementation with its substituted type.
    pub(crate) fn trait_impl_const_signature(&self, data: &ConstData, ty: &str) -> String {
        format!("const {}: {ty}", self.syntax.identifier(&data.name))
    }

    /// Render a function reached through the editor-facing member projection.
    pub fn member_function_signature(&self, function: MemberFunction<'_>) -> String {
        self.function_signature(function.data())
    }

    /// The completion list already shows the name. Keep the receiver and argument types
    /// so `fn read<T>(&self, buf: &mut T) -> usize` fits as `fn(&self, &mut T) -> usize`.
    pub fn compact_function_signature(&self, function: MemberFunction<'_>) -> String {
        let signature = &function.data().signature;
        let mut output = String::new();
        Self::write_function_prefix(&mut output, signature);
        output.push('(');
        for (index, param) in signature.params().iter().enumerate() {
            if index > 0 {
                output.push_str(", ");
            }
            match param.kind {
                ParamKind::SelfParam(_) => output.push_str(&param.pat),
                ParamKind::Variadic => output.push_str("..."),
                ParamKind::Normal => match &param.ty {
                    Some(ty) => write!(output, "{}", self.syntax.type_ref(ty))
                        .expect("string writes should not fail"),
                    None => output.push('_'),
                },
            }
        }
        output.push(')');
        self.write_return_type(&mut output, signature);
        output
    }

    /// Render the declaration and locate the parameters the caller writes as arguments.
    pub fn call_signature(
        &self,
        function: MemberFunction<'_>,
        param_offset: usize,
    ) -> CallSignature {
        let mut parameters = Vec::new();
        let label = self.render_function_signature(function.data(), |index, range| {
            if index >= param_offset {
                parameters.push(range);
            }
        });
        CallSignature { label, parameters }
    }

    /// Show the parameter types of a callable value, preserving a tuple constructor's name.
    /// A closure such as `|x: u8, flag: bool| flag` displays as `|u8, bool| -> bool`.
    pub fn callable_signature(
        &self,
        db: &IndexedViewDb<'_>,
        callable: &IndexedType,
    ) -> anyhow::Result<Option<CallSignature>> {
        let constructor_signature;
        let (mut label, close, params, ret) = match callable.raw() {
            Ty::FnPointer { params, ret } => {
                ("fn(".to_owned(), ')', params.as_slice(), ret.as_ref())
            }
            Ty::Closure(ClosureTy { params, ret, .. }) => {
                ("|".to_owned(), '|', params.as_slice(), ret.as_ref())
            }
            Ty::FnDef(item) => {
                let FnDefRef::Constructor(constructor) = item.def else {
                    return Ok(None);
                };
                let items = ItemStoreQuery::new(db);
                let Some(owner) = items.type_def_name(constructor.owner())? else {
                    return Ok(None);
                };
                let mut label = self.syntax.identifier(owner).to_string();
                if let ConstructorRef::Variant(variant) = constructor {
                    let Some(data) = items.enum_variant_data(variant)? else {
                        return Ok(None);
                    };
                    write!(label, "::{}", self.syntax.identifier(&data.variant.name))
                        .expect("string writes should not fail");
                }
                let Some(signature) = SemanticSignatureQuery::new(db, db)
                    .constructor(constructor, &item.args)
                    .context("read tuple constructor signature")?
                else {
                    return Ok(None);
                };
                constructor_signature = signature;
                label.push('(');
                (
                    label,
                    ')',
                    constructor_signature.params.as_slice(),
                    &constructor_signature.call_return,
                )
            }
            // TODO: Expose the selected signature for trait bounds and custom Deref.
            _ => return Ok(None),
        };

        let types = TypeRenderer::new(db, self.syntax.edition());
        let mut parameters = Vec::with_capacity(params.len());
        for (index, param) in params.iter().enumerate() {
            if index > 0 {
                label.push_str(", ");
            }
            let start = label.len();
            label.push_str(types.render_ty(param)?.as_deref().unwrap_or("_"));
            parameters.push(start..label.len());
        }
        label.push(close);
        if !matches!(ret, Ty::Unit) {
            label.push_str(" -> ");
            label.push_str(types.render_ty(ret)?.as_deref().unwrap_or("_"));
        }

        Ok(Some(CallSignature { label, parameters }))
    }

    /// Render a type alias signature.
    pub fn type_alias_signature(&self, data: &TypeAliasData) -> String {
        let bounds = if data.signature.bounds().is_empty() {
            String::new()
        } else {
            format!(": {}", self.syntax.type_bounds(data.signature.bounds()))
        };
        let mut signature = format!(
            "{}type {}{}{}{}",
            Self::visibility_prefix(&data.visibility),
            self.syntax.identifier(&data.name),
            self.generic_params_opt(data.signature.generics()),
            bounds,
            self.where_clause_opt(data.signature.generics()),
        );
        if let Some(ty) = data.signature.aliased_ty() {
            signature.push_str(" = ");
            write!(signature, "{}", self.syntax.type_ref(ty))
                .expect("string writes should not fail");
        }
        signature
    }

    /// Render a const signature.
    pub fn const_signature(&self, data: &ConstData) -> String {
        let visibility = Self::visibility_prefix(&data.visibility);
        let name = self.syntax.identifier(&data.name);
        match data.signature.ty() {
            Some(ty) => format!("{visibility}const {name}: {}", self.syntax.type_ref(ty)),
            None => format!("{visibility}const {name}: _"),
        }
    }

    /// Render a static signature.
    pub fn static_signature(&self, data: &StaticData) -> String {
        let visibility = Self::visibility_prefix(&data.visibility);
        let mut_prefix = matches!(data.mutability, Mutability::Mutable)
            .then_some("mut ")
            .unwrap_or_default();
        let name = self.syntax.identifier(&data.name);
        match data.ty.as_ref() {
            Some(ty) => format!(
                "{visibility}static {mut_prefix}{name}: {}",
                self.syntax.type_ref(ty)
            ),
            None => format!("{visibility}static {mut_prefix}{name}: _"),
        }
    }

    /// Render a field signature.
    pub fn field_signature(&self, data: FieldData<'_>) -> Option<String> {
        self.field_item_signature(data.field)
    }

    /// Render a field reached through the editor-facing member projection.
    pub fn member_field_signature(&self, field: MemberField<'_>) -> Option<String> {
        self.field_signature(field.data())
    }

    /// Render a field selected below an enum variant.
    pub fn enum_variant_field_signature(
        &self,
        field: MemberEnumVariantField<'_>,
    ) -> Option<String> {
        self.field_signature(field.data())
    }

    /// Render an enum variant signature.
    pub fn enum_variant_signature(&self, variant: &EnumVariantItem) -> String {
        let name = self.syntax.identifier(&variant.name);
        match &variant.fields {
            FieldList::Named(fields) if fields.is_empty() => format!("{name} {{}}"),
            FieldList::Named(fields) => {
                let rendered = Self::capped_inline_rows(
                    fields
                        .iter()
                        .map(|field| self.record_field_signature(field)),
                    fields.len(),
                );
                format!("{name} {{ {} }}", rendered.join(", "))
            }
            FieldList::Tuple(fields) => {
                let rendered = Self::capped_inline_rows(
                    fields.iter().map(|field| self.tuple_field_signature(field)),
                    fields.len(),
                );
                format!("{name}({})", rendered.join(", "))
            }
            FieldList::Unit => name.to_string(),
        }
    }

    /// Render a body binding signature.
    pub fn binding_signature(
        &self,
        db: &IndexedViewDb<'_>,
        data: &BindingData,
        ty: Option<&Ty>,
    ) -> anyhow::Result<String> {
        let rendered_ty = ty
            .map(|ty| TypeRenderer::new(db, self.syntax.edition()).render_ty(ty))
            .transpose()?
            .flatten();

        let mut signature = "let ".to_string();
        match data.name.as_deref() {
            Some(name) => write!(signature, "{}", self.syntax.identifier(name))
                .expect("string writes should not fail"),
            None => signature.push_str("<unsupported>"),
        }
        signature.push_str(": ");
        match (rendered_ty, data.annotation.as_ref()) {
            (Some(ty), _) => signature.push_str(&ty),
            (None, Some(ty)) => write!(signature, "{}", self.syntax.type_ref(ty))
                .expect("string writes should not fail"),
            (None, None) => signature.push('_'),
        }

        Ok(signature)
    }

    fn visibility_prefix(visibility: &VisibilityLevel) -> String {
        if matches!(visibility, VisibilityLevel::Private) {
            String::new()
        } else {
            format!("{visibility} ")
        }
    }

    fn write_function_prefix(output: &mut String, signature: &FunctionSignature) {
        let qualifiers = signature.qualifiers();
        if qualifiers.is_const {
            output.push_str("const ");
        }
        if qualifiers.is_async {
            output.push_str("async ");
        }
        if signature.is_unsafe_to_call() {
            output.push_str("unsafe ");
        }
        if let Some(abi) = signature.extern_abi() {
            output.push_str("extern ");
            output.push_str(abi);
            output.push(' ');
        }
        output.push_str("fn");
    }

    fn render_function_signature(
        &self,
        data: &FunctionData,
        mut parameter_range: impl FnMut(usize, Range<usize>),
    ) -> String {
        let mut signature = Self::visibility_prefix(&data.visibility);
        Self::write_function_prefix(&mut signature, &data.signature);
        write!(signature, " {}", self.syntax.identifier(&data.name))
            .expect("string writes should not fail");
        let generics = data.signature.generics();
        signature.push_str(&self.generic_params_opt(generics));
        signature.push('(');
        for (index, param) in data.signature.params().iter().enumerate() {
            if index > 0 {
                signature.push_str(", ");
            }
            let start = signature.len();
            signature.push_str(&self.param_signature(param));
            parameter_range(index, start..signature.len());
        }
        signature.push(')');
        self.write_return_type(&mut signature, &data.signature);
        signature.push_str(&self.where_clause_opt(generics));

        signature
    }

    fn write_return_type(&self, output: &mut String, signature: &FunctionSignature) {
        if let Some(ret_ty) = signature.ret_ty()
            && !matches!(ret_ty, TypeRef::Unit)
        {
            write!(output, " -> {}", self.syntax.type_ref(ret_ty))
                .expect("string writes should not fail");
        }
    }

    fn param_signature(&self, param: &ParamItem) -> String {
        match &param.ty {
            Some(ty) => format!("{}: {}", param.pat, self.syntax.type_ref(ty)),
            None => param.pat.clone(),
        }
    }

    fn item_with_fields(&self, header: String, fields: &FieldList) -> String {
        match fields {
            FieldList::Named(fields) => self.item_with_record_fields(header, fields),
            FieldList::Tuple(fields) => self.item_with_tuple_fields(header, fields),
            FieldList::Unit => header,
        }
    }

    fn item_with_record_fields(&self, header: String, fields: &[FieldItem]) -> String {
        if fields.is_empty() {
            return format!("{header} {{}}");
        }

        Self::format_block(
            header,
            fields
                .iter()
                .map(|field| self.record_field_signature(field)),
        )
    }

    fn item_with_tuple_fields(&self, header: String, fields: &[FieldItem]) -> String {
        let mut rendered = fields
            .iter()
            .take(MEMBER_PREVIEW_LIMIT)
            .map(|field| self.tuple_field_signature(field))
            .collect::<Vec<_>>();
        if fields.len() > MEMBER_PREVIEW_LIMIT {
            rendered.push("...".to_string());
        }

        format!("{header}({});", rendered.join(", "))
    }

    fn capped_inline_rows(rows: impl Iterator<Item = String>, total_len: usize) -> Vec<String> {
        let mut rendered = rows.take(MEMBER_PREVIEW_LIMIT).collect::<Vec<_>>();
        if total_len > MEMBER_PREVIEW_LIMIT {
            rendered.push("...".to_string());
        }
        rendered
    }

    fn format_block(header: String, rows: impl Iterator<Item = String>) -> String {
        let mut rendered = rows.take(MEMBER_PREVIEW_LIMIT + 1).collect::<Vec<_>>();
        let truncated = rendered.len() > MEMBER_PREVIEW_LIMIT;
        rendered.truncate(MEMBER_PREVIEW_LIMIT);
        if truncated {
            rendered.push("...".to_string());
        }

        let body = rendered
            .into_iter()
            .map(|row| format!("    {row},"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{header} {{\n{body}\n}}")
    }

    fn record_field_signature(&self, field: &FieldItem) -> String {
        self.field_item_signature(field).unwrap_or_else(|| {
            format!(
                "{}<missing>: {}",
                Self::visibility_prefix(&field.visibility),
                self.syntax.type_ref(&field.ty)
            )
        })
    }

    fn tuple_field_signature(&self, field: &FieldItem) -> String {
        format!(
            "{}{}",
            Self::visibility_prefix(&field.visibility),
            self.syntax.type_ref(&field.ty)
        )
    }

    fn field_item_signature(&self, field: &FieldItem) -> Option<String> {
        let label = self.syntax.field_key(field.key.as_ref()?);
        Some(format!(
            "{}{}: {}",
            Self::visibility_prefix(&field.visibility),
            label,
            self.syntax.type_ref(&field.ty)
        ))
    }

    fn generic_params(&self, generics: &GenericParams) -> String {
        let mut params = Vec::new();

        params.extend(generics.lifetimes.iter().map(|param| {
            let mut text = self.syntax.name(&param.name).to_string();
            if !param.bounds.is_empty() {
                text.push_str(": ");
                for (index, bound) in param.bounds.iter().enumerate() {
                    if index > 0 {
                        text.push_str(" + ");
                    }
                    write!(text, "{}", self.syntax.name(bound))
                        .expect("string writes should not fail");
                }
            }
            text
        }));
        params.extend(generics.type_or_consts.iter().map(|param| match param {
            TypeOrConstParamData::Type(param) => {
                let mut text = self.syntax.identifier(&param.name).to_string();
                if !param.bounds.is_empty() {
                    text.push_str(": ");
                    write!(text, "{}", self.syntax.type_bounds(&param.bounds))
                        .expect("string writes should not fail");
                }
                if let Some(default) = &param.default {
                    text.push_str(" = ");
                    write!(text, "{}", self.syntax.type_ref(default))
                        .expect("string writes should not fail");
                }
                text
            }
            TypeOrConstParamData::Const(param) => {
                let mut text = format!("const {}", self.syntax.identifier(&param.name));
                if let Some(ty) = &param.ty {
                    text.push_str(": ");
                    write!(text, "{}", self.syntax.type_ref(ty))
                        .expect("string writes should not fail");
                }
                if let Some(default) = &param.default {
                    text.push_str(" = ");
                    text.push_str(default.as_str());
                }
                text
            }
        }));

        if params.is_empty() {
            String::new()
        } else {
            format!("<{}>", params.join(", "))
        }
    }

    /// Emit only the generic declarations an impl item must repeat.
    fn write_trait_impl_generic_params(
        &self,
        output: &mut String,
        generics: Option<&GenericParams>,
    ) {
        let Some(generics) = generics else {
            return;
        };
        if generics.lifetimes.is_empty() && generics.type_or_consts.is_empty() {
            return;
        }

        output.push('<');
        let mut first = true;
        for param in &generics.lifetimes {
            if !first {
                output.push_str(", ");
            }
            first = false;
            write!(output, "{}", self.syntax.name(&param.name))
                .expect("string writes should not fail");
        }
        for param in &generics.type_or_consts {
            if !first {
                output.push_str(", ");
            }
            first = false;
            match param {
                TypeOrConstParamData::Type(param) => {
                    write!(output, "{}", self.syntax.identifier(&param.name))
                        .expect("string writes should not fail");
                }
                TypeOrConstParamData::Const(param) => {
                    write!(output, "const {}: ", self.syntax.identifier(&param.name))
                        .expect("string writes should not fail");
                    if let Some(ty) = &param.ty {
                        write!(output, "{}", self.syntax.type_ref(ty))
                            .expect("string writes should not fail");
                    } else {
                        output.push('_');
                    }
                }
            }
        }
        output.push('>');
    }

    fn generic_params_opt(&self, generics: Option<&GenericParams>) -> String {
        generics
            .map(|generics| self.generic_params(generics))
            .unwrap_or_default()
    }

    fn where_clause(&self, generics: &GenericParams) -> String {
        if generics.where_predicates.is_empty() {
            return String::new();
        }

        format!(
            " where {}",
            generics
                .where_predicates
                .iter()
                .map(|predicate| self.where_predicate(predicate))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    fn where_clause_opt(&self, generics: Option<&GenericParams>) -> String {
        generics
            .map(|generics| self.where_clause(generics))
            .unwrap_or_default()
    }

    fn where_predicate(&self, predicate: &WherePredicate) -> String {
        match predicate {
            WherePredicate::Type { ty, bounds } => {
                if bounds.is_empty() {
                    self.syntax.type_ref(ty).to_string()
                } else {
                    format!(
                        "{}: {}",
                        self.syntax.type_ref(ty),
                        self.syntax.type_bounds(bounds)
                    )
                }
            }
            WherePredicate::Lifetime { lifetime, bounds } => {
                let mut text = format!("{}: ", self.syntax.name(lifetime));
                for (index, bound) in bounds.iter().enumerate() {
                    if index > 0 {
                        text.push_str(" + ");
                    }
                    write!(text, "{}", self.syntax.name(bound))
                        .expect("string writes should not fail");
                }
                text
            }
            WherePredicate::Unsupported(text) => format!("<unsupported:{text}>"),
        }
    }
}
