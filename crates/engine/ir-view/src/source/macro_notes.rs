//! Hover and navigation notes attached by an expander to tokens in its input.

use rg_def_map::{DefMapQuery, ExpanderInputNote, NamespaceSet};
use rg_ir_model::{CrateRef, FileId, Span, identity::DeclarationRef};
use rg_semantic_ir::SourceSelection;
use rg_syntax::{AstNode as _, algo::find_node_at_offset, ast};

use super::SourceOccurrenceView;
use crate::lookup::resolution::ResolutionView;

impl<'db> SourceOccurrenceView<'_, 'db> {
    fn macro_notes_at(
        &self,
        krate: CrateRef,
        file: FileId,
        offset: u32,
    ) -> anyhow::Result<Vec<&ExpanderInputNote>> {
        if !self.db.has_expanders(krate)? {
            return Ok(Vec::new());
        }
        let mut records = self.db.expander_notes_at(krate, file, offset)?;
        // Body macros record notes in their own source table. Open it only for a cursor
        // inside a bang invocation or the attributes of a block-local declaration.
        let root = self.db.source_syntax(krate, file)?.syntax_node();
        let has_body_notes = offset <= u32::from(root.text_range().end())
            && find_node_at_offset::<ast::TokenTree>(&root, offset.into()).is_some_and(|tree| {
                tree.syntax().ancestors().any(|n| {
                    ast::MacroCall::can_cast(n.kind())
                        || (ast::Attr::can_cast(n.kind())
                            && n.ancestors().any(|p| ast::BlockExpr::can_cast(p.kind())))
                })
            });
        if has_body_notes {
            for (_, body) in self
                .db
                .body_ir
                .bodies(krate, SourceSelection::at(file, offset))?
            {
                records.extend(
                    body.sources()
                        .macro_notes()
                        .iter()
                        .filter(|r| r.file == file && r.span.contains(offset)),
                );
            }
        }
        Ok(records)
    }

    /// Read the Markdown for each note attached to the written token at the cursor.
    pub fn macro_note_documentation_at(
        &self,
        krate: CrateRef,
        file: FileId,
        offset: u32,
    ) -> anyhow::Result<Vec<(Span, String)>> {
        let defs = DefMapQuery::new(self.db);
        let mut docs = Vec::new();
        for note in self.macro_notes_at(krate, file, offset)? {
            if let Some(markdown) = note.documentation(self.db.queries, &defs)? {
                docs.push((note.span, markdown));
            }
        }
        Ok(docs)
    }

    pub fn macro_note_destinations_at(
        &self,
        krate: CrateRef,
        file: FileId,
        offset: u32,
    ) -> anyhow::Result<Vec<DeclarationRef>> {
        let resolution = ResolutionView::new(self.db);
        let mut targets = Vec::new();
        for note in self.macro_notes_at(krate, file, offset)? {
            if let Some(path) = &note.target
                && let Some(target) =
                    resolution.declaration_for_module_path(note.module, path, NamespaceSet::ALL)?
            {
                targets.push(target);
            }
        }
        Ok(targets)
    }
}
