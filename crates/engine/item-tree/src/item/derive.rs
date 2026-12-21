//! The small part of derive attributes needed after the syntax tree is released.
//!
//! Keep paths here rather than deciding that a spelling such as `Clone` is a builtin. Imports can
//! rename a builtin or bring a different derive with that name into scope.

use rg_cfg_eval::{CfgExpr, CfgGate, CfgPredicate, UnsafeAttrHandling, visit_guarded_outer_metas};
use rg_ir_model::{CrateRef, Path, SourceId};
use rg_std::{MemorySize, Shrink};
use rg_syntax::{AstNode as _, T, TextRange, ast};
use wincode::{SchemaRead, SchemaWrite};

use crate::RecordSource;

/// Construction-only attributes for derives on one struct, union or enum.
///
/// Field and variant payloads are also retained in Semantic IR. Keep derive-only cfg metadata
/// here so every resident field does not pay for an attribute container after construction.
#[derive(Debug, Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct DeriveAttrs {
    pub calls: Vec<DeriveMacroCall>,
    /// Sparse cfg gates indexed by field order, flattened across enum variants.
    /// Ungated fields have no entry but still take an index. Enum fields include their variant's
    /// gates, so a disabled variant cannot add trait bounds through its fields.
    pub field_cfg: Vec<(usize, CfgExpr)>,
    /// Conditions under which unit variants can serve as `#[default]`.
    /// Expansion counts enabled entries to require exactly one default variant.
    pub default_variants: Vec<CfgExpr>,
}

impl DeriveAttrs {
    pub(crate) fn from_struct_or_union(
        item: &impl ast::HasAttrs,
        fields: Option<ast::FieldList>,
        dollar_crate: Option<CrateRef>,
        source: &mut dyn RecordSource,
    ) -> Self {
        let mut attrs = Self {
            calls: DeriveMacroCall::from_attrs(item, dollar_crate, source),
            ..Self::default()
        };
        if !attrs.calls.is_empty() {
            attrs.collect_field_cfg(fields, &CfgExpr::default(), &mut 0);
        }
        attrs
    }

    pub(crate) fn from_enum(
        item: &ast::Enum,
        dollar_crate: Option<CrateRef>,
        source: &mut dyn RecordSource,
    ) -> Self {
        let mut attrs = Self {
            calls: DeriveMacroCall::from_attrs(item, dollar_crate, source),
            ..Self::default()
        };
        if !attrs.calls.is_empty()
            && let Some(variants) = item.variant_list()
        {
            let mut next_field = 0;
            for variant in variants.variants() {
                if let Some(default) = DeriveMacroCall::default_variant_cfg(&variant) {
                    attrs.default_variants.push(default);
                }
                attrs.collect_field_cfg(
                    variant.field_list(),
                    &CfgExpr::from_attrs(&variant),
                    &mut next_field,
                );
            }
        }
        attrs
    }

    /// Keep the conditions that decide which fields can contribute bounds to a derived impl.
    fn collect_field_cfg(
        &mut self,
        fields: Option<ast::FieldList>,
        parent: &CfgExpr,
        next_field: &mut usize,
    ) {
        let fields: Vec<CfgExpr> = match fields {
            Some(ast::FieldList::RecordFieldList(fields)) => fields
                .fields()
                .map(|field| CfgExpr::from_attrs(&field))
                .collect(),
            Some(ast::FieldList::TupleFieldList(fields)) => fields
                .fields()
                .map(|field| CfgExpr::from_attrs(&field))
                .collect(),
            None => Vec::new(),
        };
        for mut cfg in fields {
            cfg.gates.extend(parent.gates.iter().cloned());
            if !cfg.gates.is_empty() {
                self.field_cfg.push((*next_field, cfg));
            }
            *next_field += 1;
        }
    }
}

/// One path from `#[derive(...)]` or `#[derive_const(...)]`, before macro name resolution.
///
/// `#[cfg_attr(feature = "extra", derive(Clone, Debug))]` produces two calls with the same
/// condition. Keep it unevaluated so each crate target can decide whether to use those calls.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
pub struct DeriveMacroCall {
    pub path: Path,
    pub location: SourceId,
    pub predicate: Option<CfgPredicate>,
}

impl DeriveMacroCall {
    pub(crate) fn from_attrs(
        item: &impl ast::HasAttrs,
        dollar_crate: Option<CrateRef>,
        source: &mut dyn RecordSource,
    ) -> Vec<Self> {
        let mut calls = Vec::new();
        visit_guarded_outer_metas(item, UnsafeAttrHandling::Keep, |meta, predicate| {
            calls.extend(
                DerivePath::from_meta(&meta, dollar_crate).map(|derive| Self {
                    path: derive.path,
                    location: source.record(derive.range),
                    predicate: predicate.clone(),
                }),
            );
        });
        calls
    }

    /// Build the condition under which this variant can be chosen by a `Default` derive.
    ///
    /// Default derives select a unit variant. Fields on the other variants impose no new generic
    /// bounds, but both the marker and the chosen variant itself can be cfg-gated.
    pub(crate) fn default_variant_cfg(variant: &ast::Variant) -> Option<CfgExpr> {
        if variant.field_list().is_some() {
            return None;
        }
        let mut defaults = Vec::new();
        let mut non_exhaustive = Vec::new();
        visit_guarded_outer_metas(
            variant,
            UnsafeAttrHandling::Keep,
            |meta, predicate| match meta.as_simple_atom().as_deref() {
                Some("default") => defaults.push(predicate.unwrap_or(CfgPredicate::True)),
                Some("non_exhaustive") => {
                    non_exhaustive.push(predicate.unwrap_or(CfgPredicate::True))
                }
                _ => {}
            },
        );
        if defaults.is_empty() {
            return None;
        }
        // A cfg-disabled marker behaves as if it were absent. Require an active `#[default]`
        // and exclude an active `#[non_exhaustive]`, in addition to the variant's own cfg.
        let mut cfg = CfgExpr::from_attrs(variant);
        cfg.gates.push(CfgGate::Direct(CfgPredicate::Any(defaults)));
        if !non_exhaustive.is_empty() {
            cfg.gates
                .push(CfgGate::Direct(CfgPredicate::Not(vec![CfgPredicate::Any(
                    non_exhaustive,
                )])));
        }
        Some(cfg)
    }
}

/// In `#[derive(serde::Serialize)]` the call covers `serde::Serialize`, while the
/// name under the cursor is just `Serialize`. We only need both ranges while reading syntax.
pub struct DerivePath {
    pub path: Path,
    pub range: TextRange,
    pub name_range: TextRange,
}

impl DerivePath {
    /// Both derive forms supply the same trait impls for ordinary calls. For example,
    /// `alloc::alloc::Global` gets its `Clone` impl from `#[derive_const(Clone, Default)]`.
    ///
    /// A derive list contains paths separated by commas. Reading tokens skips comments
    /// without losing the original range of each path, including a renamed import.
    /// The expansion's defining crate gives a path like `$crate::Duplicate` its root;
    /// ordinary source lowering has no such origin.
    pub fn from_meta(
        meta: &ast::Meta,
        dollar_crate: Option<CrateRef>,
    ) -> impl Iterator<Item = Self> {
        let mut path_text = String::new();
        let mut start = None;
        let mut name_range = TextRange::default();
        meta.as_simple_call()
            .filter(|(name, _)| matches!(name.as_str(), "derive" | "derive_const"))
            .into_iter()
            .flat_map(|(_, tokens)| tokens.syntax().children_with_tokens())
            .filter_map(|it| it.into_token())
            .filter_map(move |token| {
                if token.kind().is_trivia() || token.kind() == T!['('] {
                    return None;
                }
                if matches!(token.kind(), T![,] | T![')']) {
                    let start = start.take()?;
                    let path = Path::from_text(&path_text, dollar_crate).map(|path| Self {
                        path,
                        range: TextRange::new(start, name_range.end()),
                        name_range,
                    });
                    path_text.clear();
                    path
                } else {
                    name_range = token.text_range();
                    start.get_or_insert(name_range.start());
                    path_text.push_str(token.text());
                    None
                }
            })
    }
}

/// The derive implemented by a macro definition marked `#[rustc_builtin_macro]`.
/// This is attached to the definition, so an imported alias keeps the same builtin kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize, Shrink)]
#[memsize(leaf)]
#[shrink(leaf)]
pub enum BuiltinDeriveKind {
    Clone,
    Copy,
    Debug,
    Default,
    Hash,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
}

impl BuiltinDeriveKind {
    pub(crate) fn from_macro_name(name: &str) -> Option<Self> {
        Some(match name {
            "Clone" => Self::Clone,
            "Copy" => Self::Copy,
            "Debug" => Self::Debug,
            "Default" => Self::Default,
            "Hash" => Self::Hash,
            "PartialEq" => Self::PartialEq,
            "Eq" => Self::Eq,
            "PartialOrd" => Self::PartialOrd,
            "Ord" => Self::Ord,
            _ => return None,
        })
    }
}
