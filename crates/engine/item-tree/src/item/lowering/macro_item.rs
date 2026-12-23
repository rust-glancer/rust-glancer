use rg_cfg_eval::{UnsafeAttrHandling, visit_guarded_outer_metas};
use rg_syntax::{AstNode as _, TextRange, ast};
use rg_text::Name;
use rg_tt::{Span, syntax_bridge::syntax_node_to_token_tree_with_span};

use super::{FromAst, MaybeFromAst, normalized_syntax};
use crate::{
    RecordSource, dollar_crate_from_span,
    item::{
        BuiltinMacroItem, BuiltinMacroKind, CfgAttrMacroUse, MacroCallInput, MacroCallItem,
        MacroDefinitionAttrs, MacroDefinitionItem, MacroUseAttr, MacroUseSelector,
    },
};

pub struct MacroRulesAst;
pub struct MacroDefAst;

pub struct MacroRulesContext<'a> {
    pub span_for_range: &'a mut dyn FnMut(TextRange) -> Span,
}

pub struct MacroDefContext<'a> {
    pub span_for_range: &'a mut dyn FnMut(TextRange) -> Span,
}

pub struct MacroCallContext<'a> {
    pub builtin: Option<BuiltinMacroItem>,
    pub call_site: Span,
    pub span_for_range: &'a mut dyn FnMut(TextRange) -> Span,
}

impl FromAst<MacroRulesAst> for MacroDefinitionItem {
    type AstNode = ast::MacroRules;
    type Context<'a> = MacroRulesContext<'a>;

    fn from_ast(item: &Self::AstNode, ctx: Self::Context<'_>) -> Self {
        Self::MacroRules {
            attrs: macro_definition_attrs(item),
            body: item.token_tree().map(|token_tree| {
                syntax_node_to_token_tree_with_span(&token_tree, ctx.span_for_range)
            }),
        }
    }
}

impl FromAst<MacroDefAst> for MacroDefinitionItem {
    type AstNode = ast::MacroDef;
    type Context<'a> = MacroDefContext<'a>;

    fn from_ast(item: &Self::AstNode, ctx: Self::Context<'_>) -> Self {
        Self::MacroDef {
            attrs: macro_definition_attrs(item),
            args: item.args().map(|token_tree| {
                syntax_node_to_token_tree_with_span(&token_tree, ctx.span_for_range)
            }),
            body: item.body().map(|token_tree| {
                syntax_node_to_token_tree_with_span(&token_tree, ctx.span_for_range)
            }),
        }
    }
}

impl MaybeFromAst for MacroUseAttr {
    type AstNode = dyn ast::HasAttrs;
    type Context<'a> = &'a mut dyn RecordSource;

    fn maybe_from_ast(item: &Self::AstNode, source: Self::Context<'_>) -> Option<Self> {
        let mut attr = Self::default();

        visit_guarded_outer_metas(item, UnsafeAttrHandling::Unwrap, |meta, predicate| {
            let Some(selector) = macro_use_selector_from_meta(&meta, source) else {
                return;
            };
            match predicate {
                Some(predicate) => attr.cfg_attr_macro_use.push(CfgAttrMacroUse {
                    predicate,
                    selector,
                }),
                None => match &mut attr.direct {
                    Some(direct) => direct.merge(&selector),
                    None => attr.direct = Some(selector),
                },
            }
        });

        (attr.direct.is_some() || !attr.cfg_attr_macro_use.is_empty()).then_some(attr)
    }
}

impl FromAst for MacroCallItem {
    type AstNode = ast::MacroCall;
    type Context<'a> = MacroCallContext<'a>;

    fn from_ast(item: &Self::AstNode, ctx: Self::Context<'_>) -> Self {
        let path_crate = item
            .path()
            .and_then(|path| path.first_segment())
            .and_then(|segment| segment.name_ref())
            .and_then(|name| name.dollar_crate_token())
            .and_then(|token| dollar_crate_from_span((ctx.span_for_range)(token.text_range())));
        Self {
            path: item.path().map(|path| normalized_syntax(&path)),
            callee: item
                .path()
                .and_then(|path| path.segment())
                .and_then(|segment| segment.name_ref())
                .map(|name_ref| Name::new(name_ref.text())),
            input: Some(MacroCallInput {
                call_site: ctx.call_site,
                path_crate,
                args: item.token_tree().map(|token_tree| {
                    syntax_node_to_token_tree_with_span(&token_tree, ctx.span_for_range)
                }),
                forwarded: Vec::new(),
            }),
            builtin: ctx.builtin,
        }
    }
}

fn macro_definition_attrs(item: &(impl ast::HasAttrs + ast::HasName)) -> MacroDefinitionAttrs {
    let mut attrs = MacroDefinitionAttrs::default();
    let name = item.name().map(|name| name.text().to_owned());

    visit_guarded_outer_metas(item, UnsafeAttrHandling::Unwrap, |meta, predicate| {
        match meta.simple_name().as_deref() {
            Some("macro_export") => match predicate {
                Some(predicate) => attrs.cfg_attr_macro_export.push(predicate),
                None => attrs.macro_export = true,
            },
            // A direct compiler hook gets its builtin behavior once macro lookup finds it.
            Some("rustc_builtin_macro") if predicate.is_none() => {
                attrs.builtin = name
                    .as_deref()
                    .map(BuiltinMacroKind::from_rustc_builtin_macro_name);
            }
            _ => {}
        }
    });

    attrs
}

fn macro_use_selector_from_meta(
    meta: &ast::Meta,
    source: &mut dyn RecordSource,
) -> Option<MacroUseSelector> {
    if meta.as_simple_atom().as_deref() == Some("macro_use") {
        return Some(MacroUseSelector { names: None });
    }

    if let Some((name, token_tree)) = meta.as_simple_call()
        && name.as_str() == "macro_use"
    {
        // Keep the individual names addressable for navigation and rename, including
        // when comments separate the names in `#[macro_use(first, second)]`.
        let names = token_tree
            .syntax()
            .children_with_tokens()
            .filter_map(|element| element.into_token())
            .filter(|token| token.kind().is_any_identifier())
            .map(|token| (Name::new(token.text()), source.record(token.text_range())))
            .collect();
        return Some(MacroUseSelector { names: Some(names) });
    }

    None
}
