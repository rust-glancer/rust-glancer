//! Hover and navigation notes attached by an expander to tokens in its input.

use rg_def_map::{DefMapQuery, ExpanderInputNote, NamespaceSet};
use rg_ir_model::{CrateRef, DefId, FileId, Span, identity::DeclarationRef};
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
            for (_, body) in self.db.body_ir.bodies_at(krate, file, offset, None)? {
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

    /// Look up the Markdown when hover asks for it. Each note identifies its description
    /// by the defining macro and an index, so existing notes can show updated wording.
    pub fn macro_note_documentation_at(
        &self,
        krate: CrateRef,
        file: FileId,
        offset: u32,
    ) -> anyhow::Result<Vec<(Span, String)>> {
        let defs = DefMapQuery::new(self.db);
        let mut docs = Vec::new();
        for note in self.macro_notes_at(krate, file, offset)? {
            if let Some(definition) = defs.macro_definition_view(DefId::Local(note.definition))?
                && let Some(markdown) =
                    definition.expander_documentation(self.db.queries, note.description)?
            {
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
