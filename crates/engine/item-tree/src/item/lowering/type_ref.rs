use rg_ir_model::{CrateRef, Mutability, SourceId};
use rg_syntax::{
    AstNode as _, Edition, TextRange,
    ast::{self, HasGenericArgs},
};
use rg_text::Name;
use rg_tt::syntax_bridge::{
    ExpansionSpanMap, SpanFactory, TokenSourceMap, TopEntryPoint, syntax_node_to_token_tree,
    token_tree_to_syntax_node,
};

use super::{FromAst, normalized_syntax};
use crate::{
    TypeSource,
    item::{
        ConstExpr, GenericArg, PatternTypeRef, TraitBoundModifier, TypeBound, TypePath,
        TypePathAnchor, TypePathSegment, TypeRef,
    },
};

impl TypeRef {
    fn pattern_from_macro(ty: &ast::MacroType, source: &mut dyn TypeSource) -> Option<Self> {
        let call = ty.macro_call()?;
        let path = call.path()?;
        if path.segment()?.name_ref()?.text() != "pattern_type"
            || path.first_segment()?.coloncolon_token().is_some()
            || path.qualifier().is_some_and(|qualifier| {
                qualifier
                    .as_single_segment()
                    .and_then(|segment| segment.crate_token())
                    .is_none()
            })
        {
            return None;
        }

        let args = call.token_tree()?;
        // Keep the original tokens so a generated `$crate` stays one identifier.
        // The temporary spans only point back into this argument list.
        let mut input = TokenSourceMap::default();
        let tokens =
            syntax_node_to_token_tree(&args, SpanFactory::body(0, 0, Edition::CURRENT), &mut input);
        let (parsed, spans) =
            token_tree_to_syntax_node(&tokens, TopEntryPoint::PatternTypeArgs, &mut |ctx| {
                ctx.edition()
            });
        let pattern = parsed.cast::<ast::PatternType>()?.ok().ok()?;
        let mut source = PatternTypeSource {
            source,
            spans,
            input,
        };
        let base = Self::from_ast(&pattern.ty()?, &mut source);
        Some(Self::Pattern(Box::new(PatternTypeRef {
            written: normalized_syntax(ty),
            base,
            is_sysroot_field: false,
        })))
    }
}

/// The argument parser places tokens at new offsets. Translate them back before
/// recording locations or looking up the defining crate of `$crate`.
struct PatternTypeSource<'a> {
    source: &'a mut dyn TypeSource,
    spans: ExpansionSpanMap,
    input: TokenSourceMap,
}

impl PatternTypeSource<'_> {
    fn original_range(&self, range: TextRange) -> Option<TextRange> {
        self.input
            .resolve(self.spans.span_for_range(range)?.origins)
    }
}

impl TypeSource for PatternTypeSource<'_> {
    fn record_type(&mut self, range: TextRange) -> Option<SourceId> {
        self.source.record_type(self.original_range(range)?)
    }

    fn dollar_crate_at(&self, range: TextRange) -> Option<CrateRef> {
        self.source.dollar_crate_at(self.original_range(range)?)
    }
}

impl FromAst for TypeRef {
    type AstNode = ast::Type;
    type Context<'a> = &'a mut dyn TypeSource;

    fn from_ast(ty: &Self::AstNode, source: Self::Context<'_>) -> Self {
        match ty.clone() {
            ast::Type::ArrayType(ty) => Self::Array {
                inner: Box::new(
                    ty.ty()
                        .map(|ty| Self::from_ast(&ty, source))
                        .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
                ),
                len: ty.const_arg().map(|arg| {
                    ConstExpr::new(
                        normalized_syntax(&arg),
                        source.record_type(arg.syntax().text_range()),
                    )
                }),
            },
            ast::Type::DynTraitType(ty) => {
                Self::DynTrait(type_bound_list_from_ast(ty.type_bound_list(), source))
            }
            ast::Type::FnPtrType(ty) => Self::FnPointer {
                params: ty
                    .param_list()
                    .into_iter()
                    .flat_map(|param_list| param_list.params())
                    .map(|param| {
                        param
                            .ty()
                            .map(|ty| Self::from_ast(&ty, source))
                            .unwrap_or_else(|| Self::Unknown(String::new()))
                    })
                    .collect(),
                ret: Box::new(
                    ty.ret_type()
                        .and_then(|ret_ty| ret_ty.ty())
                        .map(|ty| Self::from_ast(&ty, source))
                        .unwrap_or(Self::Unit),
                ),
            },
            ast::Type::ForType(ty) => ty
                .ty()
                .map(|ty| Self::from_ast(&ty, source))
                .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
            ast::Type::ImplTraitType(ty) => {
                Self::ImplTrait(type_bound_list_from_ast(ty.type_bound_list(), source))
            }
            ast::Type::InferType(_) => Self::Infer,
            ast::Type::MacroType(ty) => Self::pattern_from_macro(&ty, source)
                .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
            ast::Type::PatternType(ty) => Self::unknown_from_text(normalized_syntax(&ty)),
            ast::Type::NeverType(_) => Self::Never,
            ast::Type::ParenType(ty) => ty
                .ty()
                .map(|ty| Self::from_ast(&ty, source))
                .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
            ast::Type::PathType(ty) => ty
                .path()
                .map(|path| Self::Path(TypePath::from_ast(&path, source)))
                .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
            ast::Type::PtrType(ty) => Self::RawPointer {
                mutability: Mutability::from_mut_token(ty.mut_token().is_some()),
                inner: Box::new(
                    ty.ty()
                        .map(|ty| Self::from_ast(&ty, source))
                        .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
                ),
            },
            ast::Type::RefType(ty) => Self::Reference {
                lifetime: ty.lifetime().map(|lifetime| Name::new(lifetime.text())),
                mutability: Mutability::from_mut_token(ty.mut_token().is_some()),
                inner: Box::new(
                    ty.ty()
                        .map(|ty| Self::from_ast(&ty, source))
                        .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
                ),
            },
            ast::Type::SliceType(ty) => Self::Slice(Box::new(
                ty.ty()
                    .map(|ty| Self::from_ast(&ty, source))
                    .unwrap_or_else(|| Self::unknown_from_text(normalized_syntax(&ty))),
            )),
            ast::Type::TupleType(ty) => {
                let fields = ty
                    .fields()
                    .map(|ty| Self::from_ast(&ty, source))
                    .collect::<Vec<_>>();
                if fields.is_empty() {
                    Self::Unit
                } else {
                    Self::Tuple(fields)
                }
            }
        }
    }
}

impl FromAst for TypePath {
    type AstNode = ast::Path;
    type Context<'a> = &'a mut dyn TypeSource;

    fn from_ast(path: &Self::AstNode, source: Self::Context<'_>) -> Self {
        let location = source.record_type(path.syntax().text_range());
        let mut ast_segments = Vec::new();
        collect_ast_path_segments(path, &mut ast_segments);
        let mut anchor = None;
        let mut segment_start = 0;
        let mut absolute = ast_segments
            .first()
            .is_some_and(|segment| segment.coloncolon_token().is_some());
        let dollar_crate = ast_segments
            .first()
            .and_then(ast::PathSegment::name_ref)
            .and_then(|name| name.dollar_crate_token())
            .and_then(|token| source.dollar_crate_at(token.text_range()))
            .map(Box::new);

        // Rust stores `<T>::Assoc` and `<T as Trait>::Assoc` as a leading type path segment.
        // Keep that as a path anchor and let the rest of the path use ordinary named segments.
        if let Some(first_segment) = ast_segments.first()
            && let Some(anchor_from_segment) = type_path_anchor_from_ast(first_segment, source)
        {
            anchor = Some(anchor_from_segment);
            segment_start = 1;
            absolute = false;
        }
        let segments = ast_segments
            .iter()
            .skip(segment_start)
            .map(|segment| type_path_segment_from_ast(segment, source))
            .collect();

        Self {
            location,
            absolute,
            dollar_crate,
            anchor,
            segments,
        }
    }
}

fn collect_ast_path_segments(path: &ast::Path, segments: &mut Vec<ast::PathSegment>) {
    if let Some(qualifier) = path.qualifier() {
        collect_ast_path_segments(&qualifier, segments);
    }

    if let Some(segment) = path.segment() {
        segments.push(segment);
    }
}

fn type_path_anchor_from_ast(
    segment: &ast::PathSegment,
    source: &mut dyn TypeSource,
) -> Option<TypePathAnchor> {
    let ast::PathSegmentKind::Type {
        type_ref,
        trait_ref,
    } = segment.kind()?
    else {
        return None;
    };

    let self_ty = type_ref.as_ref().map(|ty| TypeRef::from_ast(ty, source))?;

    let trait_ty = match trait_ref {
        Some(trait_ref) => Some(
            trait_ref
                .path()
                .map(|path| TypeRef::Path(TypePath::from_ast(&path, source)))?,
        ),
        None => None,
    };

    Some(TypePathAnchor::from_parts(self_ty, trait_ty))
}

fn type_path_segment_from_ast(
    segment: &ast::PathSegment,
    source: &mut dyn TypeSource,
) -> TypePathSegment {
    let name = segment
        .name_ref()
        .map(|name| Name::new(name.text()))
        .unwrap_or_else(Name::missing);
    let span = segment
        .name_ref()
        .map(|name| name.syntax().text_range())
        .unwrap_or_else(|| segment.syntax().text_range());
    let mut args = Vec::new();

    if let Some(arg_list) = segment.generic_arg_list() {
        args.extend(
            arg_list
                .generic_args()
                .map(|arg| GenericArg::from_ast(&arg, source)),
        );
    }

    if let Some(parenthesized_args) = segment.parenthesized_arg_list() {
        let params = parenthesized_args
            .type_args()
            .map(|arg| {
                arg.ty()
                    .map(|ty| TypeRef::from_ast(&ty, source))
                    .unwrap_or_else(|| TypeRef::unknown_from_text(normalized_syntax(&arg)))
            })
            .collect();
        let ret = segment
            .ret_type()
            .and_then(|ret_ty| ret_ty.ty())
            .map(|ty| TypeRef::from_ast(&ty, source))
            .unwrap_or(TypeRef::Unit);

        args.push(GenericArg::FnTraitArgs {
            params,
            ret: Box::new(ret),
        });
    }

    TypePathSegment {
        name,
        args,
        location: source.record_type(span),
    }
}

impl FromAst for GenericArg {
    type AstNode = ast::GenericArg;
    type Context<'a> = &'a mut dyn TypeSource;

    fn from_ast(arg: &Self::AstNode, source: Self::Context<'_>) -> Self {
        match arg.clone() {
            ast::GenericArg::AssocTypeArg(arg) => {
                let name_ref = arg.name_ref();
                Self::AssocType {
                    name: name_ref
                        .as_ref()
                        .map(|name| Name::new(name.text()))
                        .unwrap_or_else(Name::missing),
                    name_location: name_ref
                        .as_ref()
                        .map(|name| source.record_type(name.syntax().text_range()))
                        .unwrap_or_else(|| source.record_type(arg.syntax().text_range())),
                    ty: arg.ty().map(|ty| TypeRef::from_ast(&ty, source)),
                }
            }
            ast::GenericArg::ConstArg(arg) => Self::Const(ConstExpr::new(
                normalized_syntax(&arg),
                source.record_type(arg.syntax().text_range()),
            )),
            ast::GenericArg::LifetimeArg(arg) => arg
                .lifetime()
                .map(|lifetime| Self::Lifetime(Name::new(lifetime.text())))
                .unwrap_or_else(|| Self::Unsupported(normalized_syntax(&arg))),
            ast::GenericArg::TypeArg(arg) => arg
                .ty()
                .map(|ty| TypeRef::from_ast(&ty, source))
                .map(Self::Type)
                .unwrap_or_else(|| Self::Unsupported(normalized_syntax(&arg))),
        }
    }
}

pub(crate) fn type_bound_list_from_ast(
    bound_list: Option<ast::TypeBoundList>,
    source: &mut dyn TypeSource,
) -> Vec<TypeBound> {
    bound_list
        .into_iter()
        .flat_map(|bound_list| bound_list.bounds())
        .map(|bound| type_bound_from_ast(bound, source))
        .collect()
}

fn type_bound_from_ast(bound: ast::TypeBound, source: &mut dyn TypeSource) -> TypeBound {
    if let Some(lifetime) = bound.lifetime() {
        return TypeBound::Lifetime(Name::new(lifetime.text()));
    }

    if let Some(ty) = bound.ty() {
        let modifier = if bound.question_mark_token().is_some() {
            TraitBoundModifier::Maybe
        } else {
            TraitBoundModifier::None
        };
        return TypeBound::Trait {
            ty: TypeRef::from_ast(&ty, source),
            modifier,
        };
    }

    TypeBound::Unsupported(normalized_syntax(&bound))
}
