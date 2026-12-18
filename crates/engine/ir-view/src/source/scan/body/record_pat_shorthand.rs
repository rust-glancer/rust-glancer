//! Source helpers for colonless record pattern fields.

use rg_body_ir::{BodyView, PatKind};
use rg_ir_model::{BindingId, FileId, PatId};
use rg_std::UniqueVec;

use super::{IndexedSourceSurface, sites::BodyScanSites};

/// Binding metadata recovered from a colonless record pattern field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct RecordPatShorthandBinding {
    pub(super) binding: BindingId,
    pub(super) surface: IndexedSourceSurface,
}

impl RecordPatShorthandBinding {
    /// Collects each binding introduced by colonless record fields in the selected source area.
    pub(super) fn collect(
        body: BodyView<'_>,
        file_id: Option<FileId>,
        offset: Option<u32>,
    ) -> Vec<Self> {
        let mut bindings = Vec::new();
        let mut seen = UniqueVec::new();
        let sites = BodyScanSites::including_expansions(body);
        sites.walk_pats(file_id, offset, |site| {
            let PatKind::Record { fields, .. } = &site.data.kind else {
                return;
            };

            for field in fields {
                if field.syntax.is_explicit() {
                    continue;
                }
                let Some(binding) = Self::binding_in_pat(body, field.pat) else {
                    continue;
                };
                if !seen.push(binding) {
                    continue;
                }
                let surface = IndexedSourceSurface::RecordShorthandValue {
                    key: field.key.clone(),
                    written_value: sites.written_shorthand_pattern(site.data, field.pat),
                };
                bindings.push(Self { binding, surface });
            }
        });
        bindings
    }

    fn binding_in_pat(body: BodyView<'_>, pat: PatId) -> Option<BindingId> {
        let pat = body.pat(pat)?;
        match &pat.kind {
            PatKind::Binding {
                binding: Some(binding),
                ..
            } => Some(*binding),
            PatKind::Box { pat } => Self::binding_in_pat(body, *pat),
            _ => None,
        }
    }
}
