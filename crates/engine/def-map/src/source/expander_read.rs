//! Source facts for written tokens an expander consumes, such as the name in
//! `#[instrument(skip(request))]`.

use std::sync::Arc;

use rg_ir_model::{
    BodySource, CrateRef, DefId, FileId, LocalDefRef, ModuleId, ModuleRef, PackageSlot, Path, Span,
};
use rg_item_tree::{file_declaration_sources, file_declarations};
use rg_macro_runtime::{ExpansionOrigin, ExpansionParseKind};
use rg_proc_macro_expander::{ExpanderDescriptionId, ExpanderNote};
use rg_source::{QueryContext, ReadError};
use rg_std::{MemorySize, Shrink};
use rg_syntax::ast;
use rg_tt::{Span as TtSpan, TopSubtree};
use wincode::{SchemaRead, SchemaWrite};

use crate::{
    ExpandedBodyMacro, MacroDefinitionEnv,
    body_macros::BodyMacroInputSources,
    macro_copies::{ForwardedMacroInputs, expansion_argument_origin},
};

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
    definition: LocalDefRef,
    description_id: ExpanderDescriptionId,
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
            description_id: note.description_id,
            target,
        }
    }

    /// The defining macro selects the bundle. Read its Markdown only when the editor asks
    /// for this note, so cached notes can still show updated wording.
    pub fn documentation(
        &self,
        db: &QueryContext<'_>,
        definitions: &impl MacroDefinitionEnv,
    ) -> Result<Option<String>, ReadError> {
        let Some(definition) = definitions.macro_definition_view(DefId::Local(self.definition))?
        else {
            return Ok(None);
        };
        definition
            .expander_documentation(db, self.description_id)
            .map_err(ReadError::Query)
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
        let inputs = file_declaration_sources(db, PackageSlot(site.anchor.package as usize), file)?;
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

/// Written reads, hover notes, and rename protection for one target or member store.
/// A protected range can contain names the real macro uses beyond the reads its rule reports.
/// Publication orders the records by file and position for editor queries.
#[derive(Debug, Clone, Default, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub(crate) struct ExpanderInputSources {
    reads: Vec<ExpanderRead>,
    notes: Vec<ExpanderInputNote>,
    rename_protected_ranges: Vec<(FileId, Span)>,
}

impl ExpanderInputSources {
    pub(crate) fn record_reads(&mut self, reads: impl IntoIterator<Item = ExpanderRead>) {
        self.reads.extend(reads);
    }

    pub(crate) fn record_notes(&mut self, notes: impl IntoIterator<Item = ExpanderInputNote>) {
        self.notes.extend(notes);
    }

    pub(crate) fn record_rename_protection(&mut self, file: FileId, site: TtSpan) {
        if let Some(range) = site.expander_input_range() {
            self.rename_protected_ranges
                .push((file, Span::from_text_range(range)));
        }
    }

    pub(super) fn publish(
        mut self,
        db: &QueryContext<'_>,
    ) -> ajika::Result<Option<ajika::Output<Self>>> {
        if self.reads.is_empty() && self.notes.is_empty() && self.rename_protected_ranges.is_empty()
        {
            return Ok(None);
        }

        self.reads
            .sort_by_key(|read| (read.file, read.span.start, read.span.end));
        self.reads.dedup();
        self.notes
            .sort_by_key(|note| (note.file, note.span.start, note.span.end));
        self.notes.dedup();
        self.rename_protected_ranges
            .sort_by_key(|(file, span)| (*file, span.start, span.end));
        self.rename_protected_ranges.dedup();

        db.output("proc-macro input sources", Arc::new(self))
            .map(Some)
    }

    pub(super) fn reads(&self, file: Option<FileId>) -> &[ExpanderRead] {
        let Some(file) = file else {
            return &self.reads;
        };
        let start = self.reads.partition_point(|read| read.file < file);
        let end = self.reads.partition_point(|read| read.file <= file);
        &self.reads[start..end]
    }

    pub(super) fn notes_at(&self, file: FileId, offset: u32) -> &[ExpanderInputNote] {
        // Each note belongs to a complete token. Distinct tokens cannot partially overlap,
        // so within a file their ends are ordered the same way as their starts.
        let start = self.notes.partition_point(|note| {
            note.file < file || note.file == file && note.span.end <= offset
        });
        let end = self
            .notes
            .partition_point(|note| (note.file, note.span.start) <= (file, offset));
        &self.notes[start..end]
    }

    pub(super) fn covers_rename_edit(&self, file: FileId, edit: Span) -> bool {
        let ranges = &self.rename_protected_ranges;
        let start = ranges.partition_point(|(range_file, _)| *range_file < file);
        ranges[start..]
            .iter()
            .take_while(|(range_file, range)| *range_file == file && range.start <= edit.start)
            .any(|(_, range)| range.contains_span(edit))
    }
}

pub struct AttributeExpression {
    pub source: BodySource,
    pub syntax: ExpandedBodyMacro<ast::Expr>,
}

/// An attribute can capture expressions that refer to function parameters and attach hover
/// notes to its written arguments. Body lowering resolves the expressions in the parameter scope.
#[derive(Default)]
pub struct FunctionAttributeInputs {
    pub expressions: Vec<AttributeExpression>,
    pub notes: Vec<ExpanderInputNote>,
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

impl ExpanderBodyExpression {
    pub(crate) fn syntax(
        &self,
        db: &QueryContext<'_>,
    ) -> ajika::Result<Option<AttributeExpression>> {
        let file = FileId::from_raw(self.site.anchor.file_id.raw_file_id());
        let inputs = file_declarations(db, PackageSlot(self.site.anchor.package as usize), file)?
            .sources
            .value(db)?;
        let Some(span) = inputs.token_span(self.site) else {
            return Ok(None);
        };
        let Some(syntax) =
            ExpansionOrigin::ProcExpander.parse((*self.tokens).clone(), ExpansionParseKind::Expr)
        else {
            return Ok(None);
        };
        if !syntax.parse.parse_errors().is_empty() {
            return Ok(None);
        }
        let expanded = ExpandedBodyMacro::from_expansion(
            syntax,
            BodyMacroInputSources::Declaration {
                sources: inputs,
                input_span: span,
            },
            self.site,
            self.defining_crate,
        );
        Ok(expanded
            .cast_root_or_child()
            .map(|syntax| AttributeExpression {
                source: BodySource::macro_generated(file, span),
                syntax,
            }))
    }
}
