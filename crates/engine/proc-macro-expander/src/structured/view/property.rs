//! Resolve a property once, while the rule is being checked. Each entry
//! describes what it accepts, what it returns and where to get the value.
//! A mixed selection, e.g. `trait.members`, still needs a check on each use.

use anyhow::{Context as _, Result};
use rg_syntax::{AstNode as _, SyntaxKind as K, SyntaxNode, TextRange, ast};
use rg_tt::tt::TokenTreesView;

use super::{Document, Value, generics::Header};
use crate::structured::{OwnerShape, scope::Shape};

const GENERIC: &[K] = &[K::STRUCT, K::ENUM, K::FN, K::IMPL, K::TRAIT, K::TYPE_ALIAS];
const MEMBERS: &[K] = &[K::FN, K::CONST, K::TYPE_ALIAS, K::MACRO_CALL];
const PARAMS: &[K] = &[K::PARAM, K::SELF_PARAM];
const GENERIC_PARAMS: &[K] = &[K::LIFETIME_PARAM, K::CONST_PARAM, K::TYPE_PARAM];
const FIELDS: &[K] = &[K::RECORD_FIELD, K::TUPLE_FIELD];

#[derive(Clone, Copy, Debug)]
pub(crate) enum NodeKind {
    Syntax(&'static [K]),
    // A struct pattern can tell us the field kind before we see the owner.
    Struct { fields: &'static [K] },
    Type,
}

impl NodeKind {
    fn accepts(self, inputs: &[K]) -> bool {
        match self {
            Self::Syntax(kinds) => kinds.iter().any(|kind| inputs.contains(kind)),
            Self::Struct { .. } => inputs.contains(&K::STRUCT),
            Self::Type => inputs.is_empty(),
        }
    }

    pub(crate) fn owner(shape: OwnerShape) -> Self {
        Self::Syntax(match shape {
            OwnerShape::Function => &[K::FN],
            OwnerShape::Trait => &[K::TRAIT],
            OwnerShape::Impl => &[K::IMPL],
            OwnerShape::NamedStruct => {
                return Self::Struct {
                    fields: &[K::RECORD_FIELD],
                };
            }
            OwnerShape::TupleStruct => {
                return Self::Struct {
                    fields: &[K::TUPLE_FIELD],
                };
            }
            // A unit struct has no rows. A shared template may still
            // iterate its empty list, just as it can on an enum.
            OwnerShape::UnitStruct => &[K::STRUCT],
            OwnerShape::StructOrEnum => &[K::STRUCT, K::ENUM],
            OwnerShape::Enum => &[K::ENUM],
        })
    }
}

#[derive(Debug)]
enum Extract {
    Plain(fn(&Document<'_>, &SyntaxNode) -> Result<Value>),
    Header(Header),
}

#[derive(Debug)]
pub(crate) struct Property {
    inputs: &'static [K],
    extract: Extract,
}

impl Property {
    pub(crate) fn resolve(source: &Shape, key: &str, with_args: bool) -> Result<(Self, Shape)> {
        let node = |kinds| Shape::Node(NodeKind::Syntax(kinds));
        let list = |kinds| Shape::List(Box::new(node(kinds)));
        let ty = Shape::Node(NodeKind::Type);
        let field_kinds = match source {
            Shape::Node(NodeKind::Struct { fields }) => *fields,
            _ => FIELDS,
        };
        let property =
            |inputs: &'static [K],
             result,
             extract: fn(&Document<'_>, &SyntaxNode) -> Result<Value>| {
                (
                    Self {
                        inputs,
                        extract: Extract::Plain(extract),
                    },
                    result,
                )
            };
        let header = |kind| {
            (
                Self {
                    inputs: GENERIC,
                    extract: Extract::Header(kind),
                },
                Shape::Tokens,
            )
        };
        let (property, result) = match key {
            "impl_generics" => header(Header::Impl),
            "type_generics" => header(Header::Type),
            "where_clause" => header(Header::Where),
            _ if with_args => anyhow::bail!("unknown expander selector {key}"),
            "outer_attrs" => property(
                &[
                    K::STRUCT,
                    K::ENUM,
                    K::FN,
                    K::IMPL,
                    K::TRAIT,
                    K::CONST,
                    K::TYPE_ALIAS,
                    K::VARIANT,
                    K::RECORD_FIELD,
                    K::TUPLE_FIELD,
                ],
                Shape::Tokens,
                |d, n| d.attrs(n),
            ),
            "name" => property(
                &[
                    K::STRUCT,
                    K::ENUM,
                    K::TRAIT,
                    K::FN,
                    K::CONST,
                    K::TYPE_ALIAS,
                    K::VARIANT,
                    K::RECORD_FIELD,
                    K::TYPE_PARAM,
                    K::LIFETIME_PARAM,
                    K::CONST_PARAM,
                ],
                Shape::Tokens,
                |_, n| {
                    let name = n.children().find(|c| {
                        ast::Name::can_cast(c.kind()) || ast::Lifetime::can_cast(c.kind())
                    });
                    Ok(name.map_or(Value::Unknown, Value::Node))
                },
            ),
            "vis" => property(
                &[
                    K::STRUCT,
                    K::ENUM,
                    K::TRAIT,
                    K::FN,
                    K::CONST,
                    K::TYPE_ALIAS,
                    K::RECORD_FIELD,
                    K::TUPLE_FIELD,
                ],
                Shape::Tokens,
                |d, n| Ok(d.optional(n.children().find_map(ast::Visibility::cast))),
            ),
            "variants" => property(&[K::ENUM], list(&[K::VARIANT]), |d, n| d.variants(n)),
            "fields" => property(
                &[K::STRUCT, K::ENUM, K::VARIANT],
                list(field_kinds),
                |d, n| Ok(Value::from(d.fields(n)?)),
            ),
            "all_fields" => property(&[K::STRUCT, K::ENUM], list(field_kinds), |d, n| {
                d.all_fields(n)
            }),
            "parent" => property(FIELDS, node(&[K::STRUCT, K::VARIANT]), |_, n| {
                Ok(Value::Node(
                    n.ancestors()
                        .skip(1)
                        .find(|p| matches!(p.kind(), K::VARIANT | K::STRUCT))
                        .context("missing field owner")?,
                ))
            }),
            "discriminant" => property(&[K::VARIANT], Shape::Tokens, |d, n| {
                let variant = ast::Variant::cast(n.clone()).expect("variant");
                let Some(eq) = variant.eq_token() else {
                    return Ok(Value::from(d.call.empty()));
                };
                d.project_range(
                    n,
                    TextRange::new(eq.text_range().start(), n.text_range().end()),
                )
            }),
            "ty" if matches!(source, Shape::Node(kind) if kind.accepts(&[K::STRUCT, K::ENUM])) => (
                Self {
                    inputs: &[K::STRUCT, K::ENUM],
                    extract: Extract::Header(Header::Owner),
                },
                Shape::Tokens,
            ),
            "ty" => property(
                &[
                    K::RECORD_FIELD,
                    K::TUPLE_FIELD,
                    K::CONST_PARAM,
                    K::CONST,
                    K::PARAM,
                    K::SELF_PARAM,
                ],
                ty,
                |d, n| {
                    let ty = n.children().find_map(ast::Type::cast);
                    // A receiver such as `&self` has no explicit type. A field
                    // like `value:` is still waiting for one.
                    if ty.is_none() && d.has_error(n.text_range()) {
                        return Ok(Value::Unknown);
                    }
                    Ok(d.optional(ty))
                },
            ),
            "last_segment" => property(&[], Shape::Tokens, |d, n| {
                if d.has_error(n.text_range()) {
                    return Ok(Value::Unknown);
                }
                Ok(d.optional(
                    ast::PathType::cast(n.clone())
                        .and_then(|p| p.path())
                        .and_then(|p| p.segment()),
                ))
            }),
            "generics" => property(GENERIC, Shape::Generics, |_, n| Ok(Value::Node(n.clone()))),
            "tokens" if matches!(source, Shape::Generics) => {
                property(GENERIC, Shape::Tokens, |d, n| {
                    Ok(d.optional(n.children().find_map(ast::GenericParamList::cast)))
                })
            }
            "params" if matches!(source, Shape::Generics) => {
                property(GENERIC, list(GENERIC_PARAMS), |d, n| d.parameters(n))
            }
            "predicates" if matches!(source, Shape::Generics) => {
                property(GENERIC, list(&[K::WHERE_PRED]), |d, n| d.predicates(n))
            }
            "bounds" => property(
                &[K::LIFETIME_PARAM, K::TYPE_PARAM, K::TYPE_ALIAS],
                Shape::Tokens,
                |d, n| Ok(d.optional(n.children().find_map(ast::TypeBoundList::cast))),
            ),
            "default" => property(GENERIC_PARAMS, Shape::Tokens, |d, n| {
                Ok(if n.kind() == K::TYPE_PARAM {
                    d.assigned(n, n.children().find_map(ast::Type::cast))
                } else {
                    d.assigned(n, n.children().find_map(ast::ConstArg::cast))
                })
            }),
            "signature" => property(&[K::FN], Shape::Tokens, |d, n| d.signature(n)),
            "qualifiers" => property(&[K::FN, K::IMPL, K::TRAIT], Shape::Tokens, |d, n| {
                d.qualifiers(n)
            }),
            "params_tokens" => property(&[K::FN], Shape::Tokens, |_, n| {
                Ok(Document::required(
                    n.children().find_map(ast::ParamList::cast),
                ))
            }),
            "params" => property(&[K::FN], list(PARAMS), |d, n| d.params(n)),
            "receiver" => property(&[K::FN], Shape::Tokens, |d, n| {
                let Some(params) = n.children().find_map(ast::ParamList::cast) else {
                    return Ok(Value::Unknown);
                };
                Ok(d.optional(params.self_param()))
            }),
            "pattern" => property(PARAMS, Shape::Tokens, |d, n| {
                Ok(d.optional(n.children().find_map(ast::Pat::cast)))
            }),
            "body" => property(&[K::FN], Shape::Tokens, |d, n| {
                let function = ast::Fn::cast(n.clone()).expect("function");
                if function.semicolon_token().is_some() {
                    return Ok(Value::from(d.call.empty()));
                }
                Ok(Document::required(function.body()))
            }),
            "return_clause" => property(&[K::FN], Shape::Tokens, |d, n| {
                Ok(d.optional(n.children().find_map(ast::RetType::cast)))
            }),
            "return_ty" => property(&[K::FN], ty, |d, n| {
                let Some(ret) = n.children().find_map(ast::RetType::cast) else {
                    return Ok(Value::from(d.call.empty()));
                };
                Ok(Document::required(ret.ty()))
            }),
            "members" => property(&[K::TRAIT, K::IMPL], list(MEMBERS), |d, n| d.members(n)),
            "supertraits" => property(&[K::TRAIT], Shape::Tokens, |d, n| {
                Ok(d.optional(n.children().find_map(ast::TypeBoundList::cast)))
            }),
            "self_ty" => property(&[K::IMPL], ty, |_, n| {
                Ok(Document::required(
                    ast::Impl::cast(n.clone()).and_then(|i| i.self_ty()),
                ))
            }),
            "trait_path" => property(&[K::IMPL], Shape::Tokens, |d, n| {
                Ok(d.optional(ast::Impl::cast(n.clone()).and_then(|i| i.trait_())))
            }),
            "value" => property(&[K::TYPE_ALIAS, K::CONST], Shape::Tokens, |d, n| {
                Ok(if n.kind() == K::CONST {
                    d.assigned(n, n.children().find_map(ast::Expr::cast))
                } else {
                    d.assigned(n, n.children().find_map(ast::Type::cast))
                })
            }),
            "kind" => property(
                &[
                    K::LIFETIME_PARAM,
                    K::TYPE_PARAM,
                    K::CONST_PARAM,
                    K::PARAM,
                    K::SELF_PARAM,
                    K::FN,
                    K::CONST,
                    K::TYPE_ALIAS,
                    K::MACRO_CALL,
                ],
                Shape::Tokens,
                |d, n| d.kind(n),
            ),
            _ => anyhow::bail!("unknown projection {key}"),
        };
        let possible = match source {
            Shape::Node(kind) => kind.accepts(property.inputs),
            Shape::Generics => matches!(key, "tokens" | "params" | "predicates"),
            _ => false,
        };
        anyhow::ensure!(possible, "invalid projection {key} on this value");
        Ok((property, result))
    }

    pub(crate) fn get(
        &self,
        doc: &Document<'_>,
        value: &Value,
        extra: TokenTreesView<'_>,
    ) -> Result<Value> {
        let Value::Node(node) = value else {
            anyhow::bail!("expected a written declaration or type")
        };
        anyhow::ensure!(
            self.inputs.is_empty() || self.inputs.contains(&node.kind()),
            "property unavailable on {:?}",
            node.kind()
        );
        match self.extract {
            Extract::Plain(extract) => extract(doc, node),
            Extract::Header(kind) => doc.header(node, kind, extra),
        }
    }
}
