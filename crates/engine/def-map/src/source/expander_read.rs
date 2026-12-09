//! Written tokens that a procedural macro consumes, such as the name in
//! `#[instrument(skip(request))]`. These are read-only references.

use std::sync::Arc;

use rg_ir_model::{
    CrateRef, FileId, LocalDefRef, ModuleId, ModuleRef, PackageSlot, Path, Span,
};
use rg_proc_macro_expander::ExpanderNote;
use rg_source::QueryContext;
use rg_std::{MemorySize, Shrink};
use rg_tt::{Span as TtSpan, TopSubtree};
use wincode::{SchemaRead, SchemaWrite};

use crate::macro_copies::{ForwardedMacroInputs, expansion_argument_origin};

#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub struct ExpanderRead {
    pub module: ModuleId,
    pub file: FileId,
    pub span: Span,
    pub target: ExpanderReadTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub enum ExpanderReadTarget {
    Parameter { declaration: Span },
    Module(Path),
    Type(Path),
    Value(Path),
}

/// Contextual help on a single written token. Following its optional destination does
/// not count the token as a Rust reference or give rename permission to edit it.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub struct ExpanderInputNote {
    pub module: ModuleRef,
    pub file: FileId,
    pub span: Span,
    pub definition: LocalDefRef,
    pub description: usize,
    pub target: Option<Path>,
}

impl ExpanderInputNote {
    pub(crate) fn new(
        module: ModuleRef,
        file: FileId,
        span: Span,
        definition: LocalDefRef,
        note: ExpanderNote,
    ) -> Self {
        let target = note
            .target
            .and_then(|path| Path::from_text(&path, Some(definition.origin.origin_crate())));
        Self {
            module,
            file,
            span,
            definition,
            description: note.description,
            target,
        }
    }

    /// Item bang macros can receive tokens forwarded through another declarative macro.
    /// Restore that input before asking the owning file for the physical range.
    pub(crate) fn item_notes(
        db: &QueryContext<'_>,
        module: ModuleRef,
        site: TtSpan,
        forwarding: Option<&ForwardedMacroInputs>,
        definition: LocalDefRef,
        notes: Vec<ExpanderNote>,
    ) -> ajika::Result<Vec<Self>> {
        if notes.is_empty() {
            return Ok(Vec::new());
        }
        let file = FileId::from_raw(site.anchor.file_id.raw_file_id());
        let inputs = rg_item_tree::file_declaration_sources(
            db,
            PackageSlot(site.anchor.package as usize),
            file,
        )?;
        Ok(notes
            .into_iter()
            .filter_map(|note| {
                let token = expansion_argument_origin(site, note.token, forwarding)?;
                Some(Self::new(
                    module,
                    file,
                    inputs.token_span(token)?,
                    definition,
                    note,
                ))
            })
            .collect())
    }
}

/// Physical ranges touched by expanders in one target. Reads have known destinations;
/// an owner range records that the actual macro could consume additional spellings.
#[derive(Debug, Clone, Default, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub(crate) struct ExpanderInputSources {
    pub(crate) reads: Vec<ExpanderRead>,
    pub(crate) notes: Vec<ExpanderInputNote>,
    pub(crate) owners: Vec<(FileId, Span)>,
}

/// Keep a function attribute's captured expression with its tokens and written origins.
/// Body lowering opens these only when the annotated function is analyzed.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub(crate) struct ExpanderBodyExpression {
    #[shrink(skip)]
    pub(crate) tokens: Arc<TopSubtree>,
    #[memsize(skip)]
    #[shrink(skip)]
    pub(crate) site: TtSpan,
    pub(crate) defining_crate: CrateRef,
}
