//! Find the calls on one item and decide which outer attributes its rules can see.

use std::{
    collections::{BTreeMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, ModuleRef, Path, ProcMacroKind};
use rg_item_tree::{DeriveMacroCall, ItemLowering};
use rg_proc_macro_expander::ExpanderDefinition;
use rg_source::QueryContext;
use rg_syntax::{
    AstNode as _, TextRange,
    ast::{self, HasAttrs as _},
    utils::normalized_syntax_text,
};
use rg_tt::{Span as TtSpan, TopSubtree};
use rg_workspace::PackageInput;

use super::owner::OwnerSyntax;
use crate::MacroDefinitionView;

pub(super) struct AttributeCall {
    pub(super) meta: ast::Meta,
    pub(super) path: Path,
}

/// The selected rule and its call site. For a re-exported macro, the definition still identifies
/// the crate that defines the macro, and the call site points back to the caller.
pub(super) struct ResolvedCall<'defs> {
    pub(super) definition: MacroDefinitionView<'defs>,
    pub(super) rule: Arc<ExpanderDefinition>,
    pub(super) site: TtSpan,
}

impl ResolvedCall<'_> {
    /// Read project data in the derive's query so saved input changes refresh its declarations.
    pub(super) fn expand_builtin_derive(
        &self,
        db: &QueryContext<'_>,
        module: ModuleRef,
        owner: &TopSubtree,
    ) -> Result<Option<TopSubtree>> {
        let Some(builtin) = self.definition.builtin_proc_macro(db)? else {
            return Ok(None);
        };
        let package = PackageInput::at(module.origin.origin_crate().package);
        let Some(root) = package.root_dir(db)?.into_os_string() else {
            return Ok(None);
        };
        builtin.expand_derive(owner, self.site, &PathBuf::from(root), |path| {
            MacroDefinitionView::read_builtin_file(db, path)
        })
    }
}

/// The calls to try in order. Derives have already been looked up for their helper names.
/// Attribute names are looked up only when reached, since an earlier rule can replace the item.
#[derive(Default)]
pub(super) struct ExpanderCalls<'defs> {
    pub(super) attributes: Vec<AttributeCall>,
    pub(super) derives: Vec<ResolvedCall<'defs>>,
    pub(super) excluded_from_capture: HashSet<TextRange>,
    pub(super) has_unresolved_derives: bool,
}

impl<'defs> ExpanderCalls<'defs> {
    /// Start with the active outer attributes in source order. A `cfg_attr` can supply both a
    /// derive and its helper, so expand it before checking which attributes are macro calls.
    pub(super) fn discover(
        owner: &OwnerSyntax,
        dollar_crate: Option<CrateRef>,
        include_attributes: bool,
        db: &QueryContext<'_>,
        cfg: CfgEvaluator<'_>,
        resolve: &mut impl FnMut(&Path) -> Result<Option<MacroDefinitionView<'defs>>>,
    ) -> Result<Self> {
        let mut active_attributes = Vec::new();
        for meta in owner
            .item
            .attrs()
            .filter(|attr| attr.kind().is_outer())
            .filter_map(|attr| attr.meta())
        {
            CfgEvaluator::collect_active_metas(Some(cfg), meta, &mut active_attributes);
        }

        let mut calls = Self::default();
        let mut helper_attr_introductions = BTreeMap::new();
        // A derive can declare helper attributes even when it has no expander in the registry.
        // Look those names up first so `#[serde(...)]` is recognized as a helper attribute.
        for meta in &active_attributes {
            let Some((name, args)) = meta.as_simple_call() else {
                continue;
            };
            if name != "derive" {
                continue;
            }
            for (path, range) in DeriveMacroCall::parse_paths(args, dollar_crate) {
                let Some(definition) = resolve(&path)? else {
                    calls.has_unresolved_derives = true;
                    continue;
                };
                for helper_attr in definition.helper_attrs() {
                    helper_attr_introductions
                        .entry(helper_attr.as_str())
                        .or_insert(range.start());
                }
                if let Some(rule) = definition
                    .expander_definition(db)?
                    .filter(|rule| rule.kind == ProcMacroKind::Derive)
                {
                    calls.derives.push(ResolvedCall {
                        definition,
                        rule,
                        site: owner.invocation_site(range),
                    });
                }
            }
        }

        // Keep `#[serde(...)]` in the captured item when it follows `#[derive(Serialize)]`.
        // An earlier `#[serde(...)]` is still a helper, so skip it as a macro call and leave it
        // out of the capture. Field and variant helper attributes stay inside the item.
        for meta in active_attributes {
            if let Some(introduced_at) = meta
                .simple_name()
                .and_then(|name| helper_attr_introductions.get(name.as_str()).copied())
            {
                let range = meta.syntax().text_range();
                if range.start() < introduced_at {
                    calls.excluded_from_capture.insert(range);
                }
                continue;
            }
            if include_attributes
                && ItemLowering::may_be_macro_attribute(meta.clone())
                && let Some(path) = meta
                    .path()
                    .and_then(|path| Path::from_text(&normalized_syntax_text(&path), dollar_crate))
            {
                calls.attributes.push(AttributeCall { meta, path });
            }
        }
        Ok(calls)
    }
}
