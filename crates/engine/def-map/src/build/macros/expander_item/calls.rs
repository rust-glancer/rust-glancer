//! Find the calls on one item and decide which outer attributes its rules can see.

use std::{
    collections::{BTreeMap, HashSet},
    sync::Arc,
};

use anyhow::Result;
use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, LocalDefRef, Path, ProcMacroKind};
use rg_item_tree::{DerivePath, ItemLowering};
use rg_proc_macro_expander::ExpanderDefinition;
use rg_source::QueryContext;
use rg_syntax::{
    AstNode as _, TextRange,
    ast::{self, HasAttrs as _},
};
use rg_text::Name;
use rg_tt::Span as TtSpan;
use rg_workspace::ExpanderDefinitionInput;
use wincode::{SchemaRead, SchemaWrite};

use super::owner::OwnerSyntax;
use crate::MacroDefinitionView;

pub(super) struct AttributeCall {
    pub(super) meta: ast::Meta,
    pub(super) path: Path,
}

/// The part of a resolved name that an expander needs. While imports settle, the
/// name can start pointing to a different macro. Keep the identity of its rule
/// here so an item query can read that rule without looking up the name again.
#[derive(Clone, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub(crate) struct ExpanderBinding {
    def_ref: LocalDefRef,
    dollar_crate: CrateRef,
    input: Option<ExpanderDefinitionInput>,
    helper_attrs: Vec<Name>,
}

impl From<MacroDefinitionView<'_>> for ExpanderBinding {
    fn from(definition: MacroDefinitionView<'_>) -> Self {
        Self {
            def_ref: definition.def_ref,
            dollar_crate: definition.data.dollar_crate,
            input: definition.expander_definition_input(),
            helper_attrs: definition.helper_attrs().to_vec(),
        }
    }
}

impl ExpanderBinding {
    pub(super) fn into_call(
        self,
        db: &QueryContext<'_>,
        kind: ProcMacroKind,
        site: TtSpan,
    ) -> ajika::Result<Option<ResolvedCall>> {
        let Some(input) = self.input else {
            return Ok(None);
        };
        let Some(rule) = input.definition(db)?.filter(|rule| rule.kind == kind) else {
            return Ok(None);
        };
        Ok(Some(ResolvedCall {
            def_ref: self.def_ref,
            dollar_crate: self.dollar_crate,
            input,
            rule,
            site,
        }))
    }
}

/// The selected rule and its call site. For a re-exported macro, the definition still identifies
/// the crate that defines the macro, and the call site points back to the caller.
pub(super) struct ResolvedCall {
    pub(super) def_ref: LocalDefRef,
    pub(super) dollar_crate: CrateRef,
    pub(super) input: ExpanderDefinitionInput,
    pub(super) rule: Arc<ExpanderDefinition>,
    pub(super) site: TtSpan,
}

/// The calls to try in order. Derives have already been looked up for their helper names.
/// Only apply attributes as we reach them, since an earlier rule can replace the item.
#[derive(Default)]
pub(super) struct ExpanderCalls {
    pub(super) attributes: Vec<AttributeCall>,
    pub(super) derives: Vec<ResolvedCall>,
    pub(super) excluded_from_capture: HashSet<TextRange>,
    pub(super) has_unresolved_derives: bool,
}

impl ExpanderCalls {
    /// Start with the active outer attributes in source order. A `cfg_attr` can supply both a
    /// derive and its helper, so expand it before checking which attributes are macro calls.
    pub(super) fn discover(
        owner: &OwnerSyntax<'_>,
        dollar_crate: Option<CrateRef>,
        include_attributes: bool,
        db: &QueryContext<'_>,
        cfg: CfgEvaluator<'_>,
        resolve: &mut impl FnMut(&Path) -> Result<Option<ExpanderBinding>>,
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
            for derive in DerivePath::from_meta(meta, dollar_crate) {
                let Some(mut definition) = resolve(&derive.path)? else {
                    calls.has_unresolved_derives = true;
                    continue;
                };
                for helper_attr in definition.helper_attrs.drain(..) {
                    helper_attr_introductions
                        .entry(helper_attr)
                        .or_insert(derive.range.start());
                }
                let site = owner.invocation_site(derive.range);
                if let Some(call) = definition.into_call(db, ProcMacroKind::Derive, site)? {
                    calls.derives.push(call);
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
                && let Some(path) = ItemLowering::macro_attribute_path(&meta, dollar_crate)
            {
                calls.attributes.push(AttributeCall { meta, path });
            }
        }
        Ok(calls)
    }
}
