use rg_ir_model::{CrateRef, FieldKey, Mutability, ProcMacroKind};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasAttrs, HasGenericParams, HasName, HasTypeBounds, HasVisibility},
};
use rg_text::Name;

use super::{FromAst, MaybeFromAst, OuterDocs, normalized_syntax, type_bound_list_from_ast};
use crate::{
    RecordSource, SourceRole,
    item::{
        ConstExpr, ConstItem, ConstParamData, DeriveAttrs, Documentation, EnumItem,
        EnumVariantItem, ExternBlockItem, FieldItem, FieldList, FunctionItem, FunctionQualifiers,
        GenericParams, ImplItem, ImplPolarity, ItemTreeId, LifetimeParamData, ParamItem, ParamKind,
        ProcMacroExport, StaticItem, StructItem, TraitItem, TypeAliasItem, TypeParamData, TypeRef,
        UnionItem, UserFacingAttrs, VisibilityLevel, WherePredicate,
    },
};

impl FromAst for GenericParams {
    type AstNode = dyn HasGenericParams;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Self {
        let mut params = Self::default();

        if let Some(param_list) = item.generic_param_list() {
            for param in param_list.generic_params() {
                match param {
                    ast::GenericParam::ConstParam(param) => {
                        params.push_const(ConstParamData {
                            name: param
                                .name()
                                .map(|name| Name::new(name.text()))
                                .unwrap_or_else(Name::missing),
                            ty: param.ty().map(|ty| TypeRef::from_ast(&ty, source)),
                            default: param.default_val().map(|value| {
                                ConstExpr::new(
                                    normalized_syntax(&value),
                                    Some(source.record(value.syntax().text_range())),
                                )
                            }),
                        });
                    }
                    ast::GenericParam::LifetimeParam(param) => {
                        params.lifetimes.push(LifetimeParamData {
                            name: param
                                .lifetime()
                                .map(|lifetime| Name::new(lifetime.text()))
                                .unwrap_or_else(Name::missing),
                            bounds: lifetime_bounds_from_ast(param.type_bound_list()),
                        });
                    }
                    ast::GenericParam::TypeParam(param) => {
                        params.push_type(TypeParamData {
                            name: param
                                .name()
                                .map(|name| Name::new(name.text()))
                                .unwrap_or_else(Name::missing),
                            bounds: type_bound_list_from_ast(param.type_bound_list(), source),
                            default: param
                                .default_type()
                                .map(|ty| TypeRef::from_ast(&ty, source)),
                        });
                    }
                }
            }
        }

        if let Some(where_clause) = item.where_clause() {
            params.where_predicates = where_clause
                .predicates()
                .map(|predicate| WherePredicate::from_ast(&predicate, source))
                .collect();
        }

        params
    }
}

impl FromAst for WherePredicate {
    type AstNode = ast::WherePred;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(predicate: &Self::AstNode, source: Self::Context<'_>) -> Self {
        if let Some(lifetime) = predicate.lifetime() {
            return Self::Lifetime {
                lifetime: Name::new(lifetime.text()),
                bounds: lifetime_bounds_from_ast(predicate.type_bound_list()),
            };
        }

        if let Some(ty) = predicate.ty() {
            return Self::Type {
                ty: TypeRef::from_ast(&ty, source),
                bounds: type_bound_list_from_ast(predicate.type_bound_list(), source),
            };
        }

        Self::Unsupported(normalized_syntax(predicate))
    }
}

impl FromAst for FunctionItem {
    type AstNode = ast::Fn;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Self {
        // Proc macros are functions syntactically, but their exported name lives in the macro
        // namespace. Retain that identity here so DefMap does not need the original attribute AST.
        let mut proc_macro_export = None;
        for attr in item.attrs().filter(|attr| attr.kind().is_outer()) {
            let Some(meta) = attr.meta() else {
                continue;
            };
            match meta.simple_name().as_deref() {
                Some("proc_macro") => {
                    if let Some(name) = item.name() {
                        proc_macro_export = Some(ProcMacroExport {
                            name: Name::new(name.text()),
                            helper_attrs: Vec::new(),
                            kind: ProcMacroKind::FunctionLike,
                        });
                    }
                }
                Some("proc_macro_attribute") => {
                    if let Some(name) = item.name() {
                        proc_macro_export = Some(ProcMacroExport {
                            name: Name::new(name.text()),
                            helper_attrs: Vec::new(),
                            kind: ProcMacroKind::Attribute,
                        });
                    }
                }
                Some("proc_macro_derive") => {
                    let ast::Meta::TokenTreeMeta(meta) = meta else {
                        continue;
                    };
                    let Some(tokens) = meta.token_tree() else {
                        continue;
                    };
                    let mut outer = tokens
                        .syntax()
                        .children_with_tokens()
                        .filter(|e| !e.kind().is_trivia());
                    let Some(name) =
                        outer.find_map(|e| e.into_token().filter(|t| t.kind().is_any_identifier()))
                    else {
                        continue;
                    };
                    let helper_attrs = outer
                        .find(|e| e.as_token().is_some_and(|t| t.text() == "attributes"))
                        .and_then(|_| outer.next())
                        .and_then(|e| e.into_node())
                        .and_then(ast::TokenTree::cast)
                        .map(|group| {
                            group
                                .syntax()
                                .children_with_tokens()
                                .filter_map(|e| e.into_token())
                                .filter(|token| token.kind().is_any_identifier())
                                .map(|token| Name::new(token.text()))
                                .collect()
                        })
                        .unwrap_or_default();
                    proc_macro_export = Some(ProcMacroExport {
                        name: Name::new(name.text()),
                        helper_attrs,
                        kind: ProcMacroKind::Derive,
                    });
                }
                Some(_) | None => {}
            }
        }

        Self {
            generics: GenericParams::from_ast(item, source),
            params: param_list_from_ast(item.param_list(), source),
            ret_ty: item
                .ret_type()
                .and_then(|ret_ty| ret_ty.ty())
                .map(|ty| TypeRef::from_ast(&ty, source)),
            qualifiers: FunctionQualifiers {
                is_async: item.async_token().is_some(),
                is_const: item.const_token().is_some(),
                is_unsafe: item.unsafe_token().is_some(),
            },
            has_body: item.semicolon_token().is_none(),
            proc_macro_export,
        }
    }
}

impl FromAst for ExternBlockItem {
    type AstNode = ast::ExternBlock;
    type Context<'a> = Vec<ItemTreeId>;

    fn from_ast(block: &Self::AstNode, items: Self::Context<'_>) -> Self {
        Self {
            items,
            abi: block
                .abi()
                .and_then(|abi| abi.string_token())
                .map(|token| token.text().to_string()),
            is_unsafe: block.unsafe_token().is_some(),
        }
    }
}

impl FromAst for StructItem {
    type AstNode = ast::Struct;
    type Context<'a> = (Option<CrateRef>, &'a mut dyn RecordSource);

    fn from_ast(item: &Self::AstNode, (dollar_crate, source): Self::Context<'_>) -> Self {
        Self {
            derives: DeriveAttrs::from_struct(item, dollar_crate, source),
            generics: GenericParams::from_ast(item, source),
            fields: FieldList::from_ast(&item.field_list(), source),
        }
    }
}

impl FromAst for UnionItem {
    type AstNode = ast::Union;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Self {
        Self {
            generics: GenericParams::from_ast(item, source),
            fields: item
                .record_field_list()
                .map(|fields| record_field_list_from_ast(&fields, source))
                .unwrap_or_default(),
        }
    }
}

impl FromAst for EnumItem {
    type AstNode = ast::Enum;
    type Context<'a> = (Option<CrateRef>, &'a mut dyn RecordSource);

    fn from_ast(item: &Self::AstNode, (dollar_crate, source): Self::Context<'_>) -> Self {
        Self {
            derives: DeriveAttrs::from_enum(item, dollar_crate, source),
            generics: GenericParams::from_ast(item, source),
            variants: item
                .variant_list()
                .map(|variant_list| {
                    variant_list
                        .variants()
                        .map(|variant| EnumVariantItem::from_ast(&variant, source))
                        .collect()
                })
                .unwrap_or_default(),
        }
    }
}

impl FromAst for EnumVariantItem {
    type AstNode = ast::Variant;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(variant: &Self::AstNode, source: Self::Context<'_>) -> Self {
        let name = variant.name();
        let location = source.record(variant.syntax().text_range());
        let name_location = name
            .as_ref()
            .map(|name| source.record(name.syntax().text_range()))
            .unwrap_or(location);

        Self {
            name: name
                .map(|name| Name::new(name.text()))
                .unwrap_or_else(Name::missing),
            location,
            name_location,
            docs: <Documentation as MaybeFromAst<OuterDocs>>::maybe_from_ast(variant, OuterDocs),
            user_facing_attrs: UserFacingAttrs::from_ast(variant),
            fields: FieldList::from_ast(&variant.field_list(), source),
        }
    }
}

impl FromAst for FieldList {
    type AstNode = Option<ast::FieldList>;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(field_list: &Self::AstNode, source: Self::Context<'_>) -> Self {
        match field_list {
            Some(ast::FieldList::RecordFieldList(fields)) => {
                Self::Named(record_field_list_from_ast(fields, source))
            }
            Some(ast::FieldList::TupleFieldList(fields)) => {
                Self::Tuple(tuple_field_list_from_ast(fields, source))
            }
            None => Self::Unit,
        }
    }
}

impl FromAst for TraitItem {
    type AstNode = ast::Trait;
    type Context<'a> = (Vec<ItemTreeId>, &'a mut dyn RecordSource);

    fn from_ast(item: &Self::AstNode, (items, source): Self::Context<'_>) -> Self {
        Self {
            generics: GenericParams::from_ast(item, source),
            super_traits: type_bound_list_from_ast(item.type_bound_list(), source),
            items,
            is_unsafe: item.unsafe_token().is_some(),
            is_auto: item.auto_token().is_some(),
        }
    }
}

impl FromAst for ImplItem {
    type AstNode = ast::Impl;
    type Context<'a> = (Vec<ItemTreeId>, &'a mut dyn RecordSource);

    fn from_ast(item: &Self::AstNode, (items, source): Self::Context<'_>) -> Self {
        let (trait_ref, self_ty) = impl_header_from_ast(item, source);

        Self {
            generics: GenericParams::from_ast(item, source),
            trait_ref,
            self_ty,
            items,
            is_unsafe: item.unsafe_token().is_some(),
            polarity: if item.excl_token().is_some() {
                ImplPolarity::Negative
            } else {
                ImplPolarity::Positive
            },
        }
    }
}

impl FromAst for TypeAliasItem {
    type AstNode = ast::TypeAlias;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Self {
        Self {
            generics: GenericParams::from_ast(item, source),
            bounds: type_bound_list_from_ast(item.type_bound_list(), source),
            aliased_ty: item.ty().map(|ty| TypeRef::from_ast(&ty, source)),
        }
    }
}

impl FromAst for ConstItem {
    type AstNode = ast::Const;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Self {
        Self {
            generics: GenericParams::from_ast(item, source),
            ty: item.ty().map(|ty| TypeRef::from_ast(&ty, source)),
            has_value: item.eq_token().is_some(),
            initializer_location: item.body().map(|body| source.record_initializer(&body)),
        }
    }
}

impl FromAst for StaticItem {
    type AstNode = ast::Static;
    type Context<'a> = &'a mut dyn RecordSource;

    fn from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Self {
        Self {
            ty: item.ty().map(|ty| TypeRef::from_ast(&ty, source)),
            mutability: Mutability::from_mut_token(item.mut_token().is_some()),
            initializer_location: item.body().map(|body| source.record_initializer(&body)),
        }
    }
}

fn param_list_from_ast(
    param_list: Option<ast::ParamList>,
    source: &mut dyn RecordSource,
) -> Vec<ParamItem> {
    let Some(param_list) = param_list else {
        return Vec::new();
    };

    let mut params = Vec::new();

    if let Some(self_param) = param_list.self_param() {
        let ty = self_param.ty().map(|ty| TypeRef::from_ast(&ty, source));
        let self_kind = if ty.is_some() {
            crate::item::SelfParamKind::Explicit
        } else if self_param.amp_token().is_some() {
            crate::item::SelfParamKind::Reference {
                mutability: rg_ir_model::Mutability::from_mut_token(
                    self_param.mut_token().is_some(),
                ),
            }
        } else {
            crate::item::SelfParamKind::Value
        };
        params.push(ParamItem {
            pat: normalized_syntax(&self_param),
            ty,
            kind: ParamKind::SelfParam(self_kind),
        });
    }

    for param in param_list.params() {
        let pat = param.pat().as_ref().map(normalized_syntax);
        // The ellipsis is its own token, including in a named parameter like `args: ...`.
        if param.dotdotdot_token().is_some() {
            params.push(ParamItem {
                pat: pat.map_or_else(|| "...".to_string(), |pat| format!("{pat}: ...")),
                ty: None,
                kind: ParamKind::Variadic,
            });
            continue;
        }
        params.push(ParamItem {
            pat: pat.unwrap_or_else(|| "<missing>".to_string()),
            ty: param.ty().map(|ty| TypeRef::from_ast(&ty, source)),
            kind: ParamKind::Normal,
        });
    }

    params
}

fn record_field_list_from_ast(
    fields: &ast::RecordFieldList,
    source: &mut dyn RecordSource,
) -> Vec<FieldItem> {
    fields
        .fields()
        .map(|field| {
            let name = field.name();
            let span = name
                .as_ref()
                .map(|name| name.syntax().text_range())
                .unwrap_or_else(|| field.syntax().text_range());

            FieldItem {
                user_facing_attrs: UserFacingAttrs::from_ast(&field),
                key: name.map(|name| FieldKey::Named(Name::new(name.text()))),
                visibility: VisibilityLevel::from_ast(&field.visibility(), ()),
                ty: field
                    .ty()
                    .map(|ty| TypeRef::from_ast(&ty, source))
                    .unwrap_or_else(|| TypeRef::unknown_from_text(normalized_syntax(&field))),
                location: source.record(span),
                docs: <Documentation as MaybeFromAst<OuterDocs>>::maybe_from_ast(&field, OuterDocs),
            }
        })
        .collect()
}

fn tuple_field_list_from_ast(
    fields: &ast::TupleFieldList,
    source: &mut dyn RecordSource,
) -> Vec<FieldItem> {
    fields
        .fields()
        .enumerate()
        .map(|(index, field)| FieldItem {
            user_facing_attrs: UserFacingAttrs::from_ast(&field),
            key: Some(FieldKey::Tuple(index)),
            visibility: VisibilityLevel::from_ast(&field.visibility(), ()),
            ty: field
                .ty()
                .map(|ty| TypeRef::from_ast(&ty, source))
                .unwrap_or_else(|| TypeRef::unknown_from_text(normalized_syntax(&field))),
            location: source.record_as(field.syntax().text_range(), SourceRole::UnnamedField),
            docs: <Documentation as MaybeFromAst<OuterDocs>>::maybe_from_ast(&field, OuterDocs),
        })
        .collect()
}

fn impl_header_from_ast(
    item: &ast::Impl,
    source: &mut dyn RecordSource,
) -> (Option<TypeRef>, TypeRef) {
    // `rg_syntax` exposes impl headers as child type nodes. The presence of `for` decides whether
    // the first type is a trait path or the inherent self type.
    let types = item
        .syntax()
        .children()
        .filter_map(ast::Type::cast)
        .collect::<Vec<_>>();

    if item.for_token().is_some() {
        let trait_ref = types
            .first()
            .cloned()
            .map(|ty| TypeRef::from_ast(&ty, source));
        let self_ty = types
            .get(1)
            .cloned()
            .map(|ty| TypeRef::from_ast(&ty, source))
            .unwrap_or_else(|| TypeRef::unknown_from_text(normalized_syntax(item)));
        return (trait_ref, self_ty);
    }

    let self_ty = types
        .first()
        .cloned()
        .map(|ty| TypeRef::from_ast(&ty, source))
        .unwrap_or_else(|| TypeRef::unknown_from_text(normalized_syntax(item)));
    (None, self_ty)
}

fn lifetime_bounds_from_ast(bound_list: Option<ast::TypeBoundList>) -> Vec<Name> {
    bound_list
        .into_iter()
        .flat_map(|bound_list| bound_list.bounds())
        .filter_map(|bound| bound.lifetime().map(|lifetime| Name::new(lifetime.text())))
        .collect()
}
