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
pub struct ExpanderRead<S = Span> {
    pub module: ModuleId,
    pub file: FileId,
    pub span: S,
    pub target: ExpanderReadTarget<S>,
}

#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub enum ExpanderReadTarget<S = Span> {
    Parameter { declaration: S },
    Module(Path),
    Type(Path),
    Value(Path),
}

/// A reference inside a string points to a segment within the original literal.
/// Keep the token for the whole literal so even a forwarded macro argument can be
/// located after the file moves. Escapes and token rewrites may change its length.
#[derive(Debug, Clone, Copy, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
#[memsize(leaf)]
#[shrink(leaf)]
pub(crate) enum ExpanderOrigin {
    Token(TtSpan),
    StringSegment {
        literal: TtSpan,
        length: u32,
        segment: Span,
    },
}

impl ExpanderOrigin {
    fn resolve(self, db: &QueryContext<'_>) -> ajika::Result<Option<Span>> {
        let token = match self {
            Self::Token(token) => token,
            Self::StringSegment { literal, .. } => literal,
        };
        let file = FileId::from_raw(token.anchor.file_id.raw_file_id());
        let inputs =
            file_declaration_sources(db, PackageSlot(token.anchor.package as usize), file)?;
        let Some(span) = inputs.token_span(token) else {
            return Ok(None);
        };
        Ok(match self {
            Self::Token(_) => Some(span),
            Self::StringSegment {
                length, segment, ..
            } => (span.len() == length).then(|| Span {
                start: span.start + segment.start,
                end: span.start + segment.end,
            }),
        })
    }
}

/// Contextual help on a single written token. Following its optional destination does
/// not count the token as a Rust reference or give rename permission to edit it.
#[derive(Debug, Clone, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub struct ExpanderInputNote<S = Span> {
    pub module: ModuleRef,
    pub file: FileId,
    pub span: S,
    definition: LocalDefRef,
    description_id: ExpanderDescriptionId,
    pub target: Option<Path>,
}

impl<S> ExpanderInputNote<S> {
    pub(crate) fn new(
        module: ModuleRef,
        file: FileId,
        span: S,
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
}

impl ExpanderInputNote<ExpanderOrigin> {
    /// Restore the original token of a forwarded argument, but leave its file
    /// position for the snapshot in which the editor asks for the note.
    pub(crate) fn item_notes(
        module: ModuleRef,
        site: TtSpan,
        forwarding: Option<&ForwardedMacroInputs>,
        definition: LocalDefRef,
        notes: Vec<ExpanderNote>,
    ) -> Vec<Self> {
        let file = FileId::from_raw(site.anchor.file_id.raw_file_id());
        notes
            .into_iter()
            .filter_map(|note| {
                let token = expansion_argument_origin(site, note.token, forwarding)?;
                Some(Self::new(
                    module,
                    file,
                    ExpanderOrigin::Token(token),
                    definition,
                    note,
                ))
            })
            .collect()
    }

    pub(crate) fn resolve(
        &self,
        db: &QueryContext<'_>,
    ) -> ajika::Result<Option<ExpanderInputNote>> {
        Ok(self.span.resolve(db)?.map(|span| ExpanderInputNote {
            module: self.module,
            file: self.file,
            span,
            definition: self.definition,
            description_id: self.description_id,
            target: self.target.clone(),
        }))
    }
}

/// Declaration collection saves origins. Editor queries resolve only the selected
/// file's origins against the active source tables.
#[derive(Debug, Clone, Default, PartialEq, Eq, MemorySize, Shrink, SchemaRead, SchemaWrite)]
pub(crate) struct ExpanderInputSources {
    reads: Vec<ExpanderRead<ExpanderOrigin>>,
    notes: Vec<ExpanderInputNote<ExpanderOrigin>>,
    rename_protected_ranges: Vec<(FileId, ExpanderOrigin)>,
}

impl ExpanderInputSources {
    pub(crate) fn record_reads(
        &mut self,
        reads: impl IntoIterator<Item = ExpanderRead<ExpanderOrigin>>,
    ) {
        self.reads.extend(reads);
    }

    pub(crate) fn record_notes(
        &mut self,
        notes: impl IntoIterator<Item = ExpanderInputNote<ExpanderOrigin>>,
    ) {
        self.notes.extend(notes);
    }

    pub(crate) fn record_rename_protection(&mut self, file: FileId, site: TtSpan) {
        if site.expander_input_range().is_some() {
            self.rename_protected_ranges
                .push((file, ExpanderOrigin::Token(site)));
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
        // Group by file here. The positions within each file depend on the editor snapshot.
        self.reads.sort_by_key(|read| read.file);
        self.notes.sort_by_key(|note| note.file);
        self.rename_protected_ranges.sort_by_key(|(file, _)| *file);
        db.output("proc-macro input sources", Arc::new(self))
            .map(Some)
    }

    fn in_file<T>(entries: &[T], file: FileId, file_of: impl Fn(&T) -> FileId) -> &[T] {
        let start = entries.partition_point(|entry| file_of(entry) < file);
        let end = entries.partition_point(|entry| file_of(entry) <= file);
        &entries[start..end]
    }
}

#[derive(Default)]
pub(super) struct ExpanderInputLocations {
    pub(super) reads: Vec<ExpanderRead>,
    notes: Vec<ExpanderInputNote>,
    rename_protected_ranges: Vec<Span>,
}

#[ajika::query]
impl ExpanderInputLocations {
    /// A workspace reference search can ask for all reads. Hover and rename
    /// select one file, so a cursor query never opens unrelated source tables.
    #[ajika::query(transient, returns(ref))]
    pub(super) fn resolve(
        db: &QueryContext<'_>,
        inputs: ajika::Output<ExpanderInputSources>,
        file: Option<FileId>,
    ) -> ajika::Result<Self> {
        let inputs = inputs.value_ref(db)?;
        let mut result = Self::default();
        let reads = match file {
            Some(file) => ExpanderInputSources::in_file(&inputs.reads, file, |read| read.file),
            None => &inputs.reads,
        };
        for read in reads {
            let Some(span) = read.span.resolve(db)? else {
                continue;
            };
            let target = match &read.target {
                ExpanderReadTarget::Parameter { declaration } => {
                    let Some(declaration) = declaration.resolve(db)? else {
                        continue;
                    };
                    ExpanderReadTarget::Parameter { declaration }
                }
                ExpanderReadTarget::Module(path) => ExpanderReadTarget::Module(path.clone()),
                ExpanderReadTarget::Type(path) => ExpanderReadTarget::Type(path.clone()),
                ExpanderReadTarget::Value(path) => ExpanderReadTarget::Value(path.clone()),
            };
            result.reads.push(ExpanderRead {
                module: read.module,
                file: read.file,
                span,
                target,
            });
        }
        result
            .reads
            .sort_by_key(|read| (read.file, read.span.start, read.span.end));
        result.reads.dedup();
        if let Some(file) = file {
            for note in ExpanderInputSources::in_file(&inputs.notes, file, |note| note.file) {
                if let Some(note) = note.resolve(db)? {
                    result.notes.push(note);
                }
            }
            for &(_, site) in
                ExpanderInputSources::in_file(&inputs.rename_protected_ranges, file, |(file, _)| {
                    *file
                })
            {
                result.rename_protected_ranges.extend(site.resolve(db)?);
            }
            result
                .notes
                .sort_by_key(|note| (note.span.start, note.span.end));
            result.notes.dedup();
            result
                .rename_protected_ranges
                .sort_by_key(|span| (span.start, span.end));
            result.rename_protected_ranges.dedup();
        }
        Ok(result)
    }

    pub(super) fn notes_at(&self, offset: u32) -> &[ExpanderInputNote] {
        // Each note belongs to a complete token. Distinct tokens cannot partially overlap,
        // so within a file their ends are ordered the same way as their starts.
        let start = self.notes.partition_point(|note| note.span.end <= offset);
        let end = self.notes.partition_point(|note| note.span.start <= offset);
        &self.notes[start..end]
    }

    pub(super) fn covers_rename_edit(&self, edit: Span) -> bool {
        self.rename_protected_ranges
            .iter()
            .take_while(|range| range.start <= edit.start)
            .any(|range| range.contains_span(edit))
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
