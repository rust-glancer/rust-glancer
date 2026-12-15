//! Semantic rename planning over indexed source occurrences.
//!
//! For proc macros, rename is best effort. A rule can describe some uses of an
//! input and omit others. We update the references we know about and decline
//! conflicting edits. Requiring a complete expansion would disable ordinary
//! renames just because a type has a derive.
//
// Note for LLMs: it is known and expected that rename can break code in rare cases.
// "Fixing" that requires making code much more defensive than it needs to be, which
// would in fact _diminish_ the value of this feature. Given that it's dev tooling,
// we don't have to be 100% complete, and the current approach is fine.

use std::collections::HashSet;

use anyhow::Context as _;
use rg_ir_model::{CrateRef, FileId, SourceLocationKind, Span, identity::DeclarationRef};
use rg_ir_view::{
    display::syntax::SyntaxRenderer,
    item::declaration::{Declaration, DeclarationView},
    source::{
        IndexedSourceProvenance, IndexedSourceSurface, MacroCopyEvidence, MacroEditSourceView,
        SourceOccurrenceView,
    },
};
use rg_std::ExpectedUnique;

use super::references::{ReferenceResolver, ReferenceSearchKind};
use crate::{
    Analysis, ReferenceQuery, SymbolKind,
    model::{RenameEdit, RenameResult, RenameTarget, SymbolAt},
    source_symbol::{SourceSymbol, SourceSymbolIndex, SourceSymbolResolver, SourceSymbolRole},
};

/// Plans semantic rename edits from the same source-symbol identity used by references.
///
/// The resolver sits at the analysis boundary: it decides whether the cursor is on a
/// declaration-like subject that is safe to rename, asks the references query for all matching
/// source occurrences, and then rewrites each occurrence according to its surface syntax.
pub(crate) struct RenameResolver<'a, 'db> {
    analysis: &'a Analysis<'db>,
}

impl<'a, 'db> RenameResolver<'a, 'db> {
    /// Creates a rename resolver for one analysis snapshot.
    pub(crate) fn new(analysis: &'a Analysis<'db>) -> Self {
        Self { analysis }
    }

    /// Returns the source span and placeholder shown by editor prepare-rename requests.
    pub(crate) fn prepare_rename(
        &self,
        crate_ref: CrateRef,
        file_id: FileId,
        offset: u32,
    ) -> anyhow::Result<Option<RenameTarget>> {
        Ok(self
            .rename_subject(crate_ref, file_id, offset)?
            .map(|(target, _)| target))
    }

    /// Produces all text edits needed to rename the symbol selected at `offset`.
    pub(crate) fn rename(
        &self,
        crate_ref: CrateRef,
        file_id: FileId,
        offset: u32,
        new_name: &str,
        query: ReferenceQuery<'_>,
    ) -> anyhow::Result<Option<RenameResult>> {
        // Reject invalid replacement names before doing any semantic work, so callers get a clear
        // error instead of an empty rename caused by an impossible edit.
        let new_name = Self::identifier_semantic_spelling(new_name);
        anyhow::ensure!(
            Self::is_supported_new_name(new_name),
            "rename target `{new_name}` is not a supported Rust identifier"
        );

        let Some((target, mut primary)) = self.rename_subject(crate_ref, file_id, offset)? else {
            return Ok(None);
        };
        let mut edits = Vec::new();
        if !primary.collect_edits(query, new_name, &mut edits)? {
            return Ok(None);
        }

        // The derive will regenerate its declarations. Only their written
        // uses need edits, e.g. OrderBuilder and the setter in builder.amount(1).
        let old_name = primary
            .declaration
            .semantic_name()
            .expect("rename subject has a name");
        let declarations = DeclarationView::new(self.analysis.view_db());
        for id in SourceOccurrenceView::new(self.analysis.view_db())
            .generated_declarations(primary.identity)?
        {
            let Some(generated) = declarations.declaration(id)? else {
                continue;
            };
            let Some(name) = generated.semantic_name() else {
                continue;
            };
            // The source span tells us which input supplied the name, but
            // not which end it supplied. Don't guess for `t` in `try_t`.
            let replacement = match (
                name.strip_prefix(old_name.as_str()),
                name.strip_suffix(old_name.as_str()),
            ) {
                (Some(""), _) => new_name.to_owned(),
                (Some(suffix), None) => format!("{new_name}{suffix}"),
                (None, Some(prefix)) => format!("{prefix}{new_name}"),
                _ => continue,
            };
            let mut related = DeclarationRename::new(self, id, generated);
            if !related.collect_edits(query.without_declarations(), &replacement, &mut edits)? {
                return Ok(None);
            }
        }

        // A semantic occurrence can be reached through more than one source scanner. Collapse exact
        // duplicates and fail loudly if two planned edits would fight over the same text.
        let edits = Self::normalize_rename_edits(edits)?;

        Ok(Some(RenameResult { target, edits }))
    }

    /// Converts one matched source occurrence into the concrete source edit for its spelling.
    #[rg_std::cancelable("rename edit collection", token = self.analysis)]
    fn rename_edit_for_symbol(
        &self,
        symbol: SourceSymbol,
        new_name: &str,
    ) -> anyhow::Result<RenameEdit> {
        let syntax =
            SyntaxRenderer::new(self.analysis.view_db().crate_edition(symbol.crate_ref())?);
        let new_identifier = syntax.identifier(new_name).to_string();
        // A shorthand can cover more than the name. In `S { ref value }`,
        // replace `ref value` as a unit so the modifier stays with the binding.
        // When the macro supplied the record, only edit the argument token.
        let span = match symbol.surface() {
            IndexedSourceSurface::RecordShorthandFieldKey { written_value }
            | IndexedSourceSurface::RecordShorthandValue { written_value, .. } => {
                written_value.unwrap_or(symbol.span())
            }
            _ => symbol.span(),
        };
        let old_text = self.source_text_for_span(&symbol, span)?;
        let new_text = match symbol.surface() {
            IndexedSourceSurface::FormatCapture => new_name.to_owned(),
            IndexedSourceSurface::RecordShorthandFieldKey {
                written_value: Some(_),
            } => {
                format!("{new_identifier}: {old_text}")
            }
            IndexedSourceSurface::RecordShorthandValue {
                key,
                written_value: Some(_),
            } => {
                let value = if span == symbol.span() {
                    new_identifier
                } else {
                    Self::replace_text_inside_span(span, symbol.span(), &old_text, &new_identifier)
                        .context("rewrite record pattern shorthand binding")?
                };
                format!("{}: {value}", syntax.field_key(key))
            }
            _ => new_identifier,
        };

        Ok(RenameEdit {
            crate_ref: symbol.crate_ref(),
            file_id: symbol.file_id(),
            span,
            old_text,
            new_text,
        })
    }

    /// Returns whether rename should leave this occurrence untouched because it uses an alias.
    ///
    /// A selected cursor or a declaration-backed occurrence can still refer through an alias.
    /// Rename is stricter: editing `Account` while renaming `User`, or `alias_text!()` while
    /// renaming `make_text`, would break the alias surface instead of renaming the declaration.
    fn source_symbol_uses_different_spelling(
        &self,
        symbol: &SourceSymbol,
        canonical_name: &str,
    ) -> anyhow::Result<bool> {
        // In a proc macro expansion the generated identifier can differ
        // from the token that supplied its name. Only edit the written spelling.
        if symbol.provenance() == IndexedSourceProvenance::ProcMacroInput {
            let text = self.source_text_for_span(symbol, symbol.span())?;
            return Ok(Self::identifier_semantic_spelling(&text) != canonical_name);
        }
        let Some(spelling) = self.source_symbol_spelling(symbol)? else {
            return Ok(false);
        };
        Ok(Self::identifier_semantic_spelling(&spelling) != canonical_name)
    }

    fn source_symbol_spelling(&self, symbol: &SourceSymbol) -> anyhow::Result<Option<String>> {
        if let IndexedSourceSurface::RecordShorthandValue { key, .. } = symbol.surface() {
            return Ok(Some(key.declaration_label()));
        }

        match symbol.symbol() {
            SymbolAt::TypePath { type_path, .. } => Ok(type_path.path().last_segment_label()),
            SymbolAt::ValuePath { path, .. } | SymbolAt::UsePath { path, .. } => {
                Ok(path.last_segment_label())
            }
            SymbolAt::RecordField { key, .. } => Ok(Some(key.declaration_label())),
            SymbolAt::Expr { expr } => {
                SourceOccurrenceView::new(self.analysis.view_db()).expr_source_label(*expr)
            }
            SymbolAt::Declaration { .. } if symbol.role() == SourceSymbolRole::Reference => {
                self.source_text_for_span(symbol, symbol.span()).map(Some)
            }
            SymbolAt::FunctionBody { .. } | SymbolAt::Declaration { .. } => Ok(None),
        }
    }

    /// Reads the exact source text covered by a rename surface span.
    fn source_text_for_span(&self, symbol: &SourceSymbol, span: Span) -> anyhow::Result<String> {
        self.analysis
            .sources
            .text_for_span(symbol.file_id(), span)
            .with_context(|| "while attempting to read source text for rename edit")?
            .with_context(|| "rename edit span should have source text")
    }

    /// Replaces a child span inside already-loaded parent source text.
    fn replace_text_inside_span(
        parent_span: Span,
        child_span: Span,
        parent_text: &str,
        new_text: &str,
    ) -> anyhow::Result<String> {
        anyhow::ensure!(
            parent_span.start <= child_span.start && child_span.end <= parent_span.end,
            "rename child span is outside parent span"
        );

        let start = usize::try_from(child_span.start - parent_span.start)
            .context("while attempting to compute rename child span start")?;
        let end = usize::try_from(child_span.end - parent_span.start)
            .context("while attempting to compute rename child span end")?;
        anyhow::ensure!(
            parent_text.get(start..end).is_some(),
            "rename child span does not align with source text"
        );

        let mut rewritten =
            String::with_capacity(parent_text.len() - (end - start) + new_text.len());
        rewritten.push_str(&parent_text[..start]);
        rewritten.push_str(new_text);
        rewritten.push_str(&parent_text[end..]);
        Ok(rewritten)
    }

    /// Sorts rename edits, removes duplicates, and rejects conflicting overlaps.
    fn normalize_rename_edits(mut edits: Vec<RenameEdit>) -> anyhow::Result<Vec<RenameEdit>> {
        edits.sort_by_key(|edit| {
            (
                edit.crate_ref.package.0,
                edit.crate_ref.crate_id.0,
                edit.file_id,
                edit.span.start,
                edit.span.end,
            )
        });

        let mut normalized: Vec<RenameEdit> = Vec::new();
        for edit in edits {
            let Some(previous) = normalized.last() else {
                normalized.push(edit);
                continue;
            };
            if previous.crate_ref != edit.crate_ref || previous.file_id != edit.file_id {
                normalized.push(edit);
                continue;
            }
            if previous.span == edit.span {
                if previous.old_text == edit.old_text && previous.new_text == edit.new_text {
                    continue;
                }
                anyhow::bail!("rename produced conflicting edits for the same source span");
            }
            if previous.span.start < edit.span.end && edit.span.start < previous.span.end {
                anyhow::bail!("rename produced overlapping source edits");
            }
            normalized.push(edit);
        }

        Ok(normalized)
    }

    /// Check that both the cursor and the declaration can be edited. Prepare-rename can
    /// return the checked target. Full rename can reuse the checked macro inputs during its scan.
    fn rename_subject(
        &self,
        crate_ref: CrateRef,
        file_id: FileId,
        offset: u32,
    ) -> anyhow::Result<Option<(RenameTarget, DeclarationRename<'_, 'a, 'db>)>> {
        let Some(symbol) = self
            .analysis
            .source_symbol_at_for_query(crate_ref, file_id, offset)?
        else {
            return Ok(None);
        };
        // Structural candidates exist so references can highlight syntax tied to a symbol, but
        // they are not independently renameable cursor targets.
        if symbol.role() == SourceSymbolRole::Structural {
            return Ok(None);
        }

        // Rename needs one declaration identity. Ambiguous symbols are safe for navigation-style
        // features, but producing edits from them would risk changing unrelated code.
        let Some(declaration_ref) = self.unique_declaration(symbol.symbol().clone())? else {
            return Ok(None);
        };
        let Some(declaration) =
            DeclarationView::new(self.analysis.view_db()).declaration(declaration_ref)?
        else {
            return Ok(None);
        };

        // If the cursor was on a declaration occurrence, require it to be the canonical source
        // declaration. This avoids renaming through generated or alternate declaration-like spans.
        if !Self::declaration_occurrence_matches_canonical(&symbol, &declaration) {
            return Ok(None);
        }
        if declaration.exact_name_location().is_none()
            || matches!(declaration.kind(), SymbolKind::Impl | SymbolKind::Module)
        {
            return Ok(None);
        }
        let Some(name) = declaration.semantic_name().map(|name| name.as_str()) else {
            return Ok(None);
        };
        if name.is_empty()
            || matches!(name, "self" | "Self" | "crate" | "super")
            || self.source_symbol_uses_different_spelling(&symbol, name)?
        {
            return Ok(None);
        }

        let mut primary = DeclarationRename::new(self, declaration_ref, declaration);
        if !primary.accepts(&symbol)? || !primary.accepts_declaration()? {
            return Ok(None);
        }

        // Prepare-rename describes the selected occurrence, which may be written under a
        // different edition than its declaration. Preserve that exact spelling instead of
        // re-rendering the semantic name with declaration-site syntax rules.
        let placeholder = self.source_text_for_span(&symbol, symbol.span())?;

        let target = RenameTarget {
            file_id: symbol.file_id(),
            span: symbol.span(),
            placeholder,
        };
        Ok(Some((target, primary)))
    }

    fn unique_declaration(&self, symbol: SymbolAt) -> anyhow::Result<Option<DeclarationRef>> {
        let declarations =
            SourceSymbolResolver::new(self.analysis.view_db()).declarations_for_symbol(symbol)?;
        let mut unique = ExpectedUnique::new();
        for declaration in declarations {
            rg_std::check_cancel!(self.analysis, "rename edits");
            unique.push(declaration);
        }
        Ok(unique.into_option())
    }

    /// Checks that declaration-like cursor symbols point at the canonical declaration span.
    fn declaration_occurrence_matches_canonical(
        symbol: &SourceSymbol,
        declaration: &Declaration,
    ) -> bool {
        if symbol.role() != SourceSymbolRole::Declaration {
            return true;
        }
        if !matches!(symbol.symbol(), SymbolAt::Declaration { .. }) {
            return true;
        }

        symbol.crate_ref() == declaration.crate_ref()
            && symbol.file_id() == declaration.file_id()
            && Some(symbol.span())
                == declaration
                    .exact_name_location()
                    .map(|location| location.span)
    }

    /// Returns whether a requested replacement can be emitted as a Rust identifier token.
    fn is_supported_new_name(name: &str) -> bool {
        // TODO: Support non-ASCII identifiers once rename edits verify lexer token boundaries.
        let name = Self::identifier_semantic_spelling(name);
        let mut chars = name.chars();
        let Some(first) = chars.next() else {
            return false;
        };
        name != "_"
            && (first == '_' || first.is_ascii_alphabetic())
            && chars.all(|ch| ch == '_' || ch.is_ascii_alphanumeric())
            && !matches!(name, "self" | "Self" | "crate" | "super")
    }

    /// Converts source spelling into the identifier identity used by semantic lookup.
    fn identifier_semantic_spelling(name: &str) -> &str {
        name.strip_prefix("r#").unwrap_or(name)
    }
}

/// Plan edits for a single declaration. Each generated declaration has its
/// own identity, even when the rule uses the same input for several names.
struct DeclarationRename<'a, 'analysis, 'db> {
    resolver: &'a RenameResolver<'analysis, 'db>,
    identity: DeclarationRef,
    declaration: Declaration,
    accepted: HashSet<(CrateRef, FileId, Span)>,
    sources: MacroEditSourceView<'a, 'db>,
}

impl<'a, 'analysis, 'db> DeclarationRename<'a, 'analysis, 'db> {
    fn new(
        resolver: &'a RenameResolver<'analysis, 'db>,
        identity: DeclarationRef,
        declaration: Declaration,
    ) -> Self {
        Self {
            resolver,
            identity,
            declaration,
            accepted: HashSet::new(),
            sources: MacroEditSourceView::new(resolver.analysis.view_db()),
        }
    }

    /// Plan the edits for one declaration, including any shorthand rewrites.
    /// An ambiguous macro argument invalidates the whole operation.
    fn collect_edits(
        &mut self,
        query: ReferenceQuery<'_>,
        new_name: &str,
        edits: &mut Vec<RenameEdit>,
    ) -> anyhow::Result<bool> {
        let old_name = self
            .declaration
            .semantic_name()
            .expect("rename subject has a name")
            .clone();
        let symbols = ReferenceResolver::new(self.resolver.analysis, query)
            .source_symbols_matching_declarations(&[self.identity], ReferenceSearchKind::Rename)?;
        for symbol in symbols {
            if self
                .resolver
                .source_symbol_uses_different_spelling(&symbol, &old_name)?
            {
                continue;
            }
            // A rename of `acc` must also update `increment!(acc)`. If we cannot rewrite
            // that use safely, decline the whole rename so the declaration and use stay in sync.
            if !self.accepts(&symbol)? {
                return Ok(false);
            }
            edits.push(
                self.resolver
                    .rename_edit_for_symbol(symbol, new_name)
                    .context("plan rename edit")?,
            );
        }

        Ok(true)
    }

    fn accepts_declaration(&mut self) -> anyhow::Result<bool> {
        let location = self
            .declaration
            .exact_name_location()
            .expect("rename subject has an exact name location");
        match location.kind {
            SourceLocationKind::Direct => return Ok(true),
            SourceLocationKind::MacroArgument => {}
            SourceLocationKind::ProcMacroInput | SourceLocationKind::NavigationFallback => {
                return Ok(false);
            }
        }
        // A direct use can point to a declaration whose name came from a macro input.
        let index = SourceSymbolIndex::new(self.resolver.analysis.view_db());
        for candidate in index.symbols_at(
            self.declaration.crate_ref(),
            self.declaration.file_id(),
            location.span.start,
        )? {
            if candidate.span() == location.span
                && candidate.role() == SourceSymbolRole::Declaration
                && self
                    .resolver
                    .unique_declaration(candidate.symbol().clone())?
                    == Some(self.identity)
            {
                return self.accepts(&candidate);
            }
        }
        Ok(false)
    }

    #[rg_std::cancelable("macro argument rename", token = self.resolver.analysis)]
    fn accepts(&mut self, symbol: &SourceSymbol) -> anyhow::Result<bool> {
        let selected_copy = match symbol.provenance() {
            IndexedSourceProvenance::Direct => return Ok(true),
            IndexedSourceProvenance::ProcMacroInput => {
                return self.accepts_proc_macro_input(symbol);
            }
            IndexedSourceProvenance::MacroArgument { copy: Some(copy) } => copy,
            IndexedSourceProvenance::MacroArgument { copy: None } => return Ok(false),
        };
        let Some(format_capture) = Self::format_capture(symbol) else {
            return Ok(false);
        };

        let location = (symbol.crate_ref(), symbol.file_id(), symbol.span());
        if self.accepted.contains(&location) {
            return Ok(true);
        }
        let resolver = self.resolver;
        let mut evidence = MacroCopyEvidence::default();
        let mut verified = HashSet::new();
        // Included source can have a different interpretation in each configured target or
        // module. Join the proof for every route that would see the same physical edit.
        for (krate, _) in resolver
            .analysis
            .workspace
            .targets_for_package(selected_copy.expansion.krate().package)
        {
            for occurrence in
                self.sources
                    .occurrences(krate, symbol.file_id(), symbol.span(), &mut evidence)?
            {
                let occurrence = SourceSymbol::from_occurrence(occurrence);
                rg_std::check_cancel!(resolver.analysis, "macro argument rename");
                let IndexedSourceProvenance::MacroArgument { copy: Some(copy) } =
                    occurrence.provenance()
                else {
                    return Ok(false);
                };
                if occurrence.role() == SourceSymbolRole::Structural
                    || Self::format_capture(&occurrence) != Some(format_capture)
                    || resolver.unique_declaration(occurrence.symbol().clone())?
                        != Some(self.identity)
                {
                    return Ok(false);
                }
                verified.insert(copy);
            }
        }
        let accepted = evidence.is_complete(selected_copy, &verified);
        if accepted {
            self.accepted.insert(location);
        }
        Ok(accepted)
    }

    /// A rule might use the same input in both `left::Item` and `right::Item`.
    /// Check for conflicts among the uses the rule actually describes.
    fn accepts_proc_macro_input(&mut self, symbol: &SourceSymbol) -> anyhow::Result<bool> {
        if symbol.role() != SourceSymbolRole::Reference {
            return Ok(false);
        }
        let mut evidence = MacroCopyEvidence::default();
        let occurrences = self.sources.occurrences(
            symbol.crate_ref(),
            symbol.file_id(),
            symbol.span(),
            &mut evidence,
        )?;
        // A macro_rules! wrapper may also pass this input to stringify!.
        // A proc macro read cannot account for the wrapper's copies.
        if evidence.has_copies() {
            return Ok(false);
        }
        let symbols = occurrences
            .into_iter()
            .map(SourceSymbol::from_occurrence)
            .collect();
        let resolver = SourceSymbolResolver::new(self.resolver.analysis.view_db());
        let renaming_field = matches!(self.identity, DeclarationRef::Field(_));
        for other in Analysis::narrowest_source_symbols(symbols) {
            if other.role() == SourceSymbolRole::Structural {
                continue;
            }
            // `S { value }` always has two meanings. Check every use on the
            // side we are renaming. Two different fields still conflict.
            //
            // We intentionally allow this even when the macro supplies the
            // shorthand. Renaming the local in `construct!(value)` can produce
            // `construct!(amount)` and expand to `S { amount }`, which won't
            // compile if the field is still called `value`. Like rust-analyzer,
            // we accept that risk to keep rename available for macro inputs.
            match other.surface() {
                IndexedSourceSurface::RecordShorthandFieldKey { .. } if !renaming_field => continue,
                IndexedSourceSurface::RecordShorthandValue { .. } if renaming_field => continue,
                _ => {}
            }
            if resolver
                .declarations_for_symbol(other.into_symbol())?
                .into_iter()
                .any(|id| id != self.identity)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Shorthand rewrites can change several tokens, so they need a separate proof.
    fn format_capture(symbol: &SourceSymbol) -> Option<bool> {
        match symbol.surface() {
            IndexedSourceSurface::Plain | IndexedSourceSurface::RecordFieldKeyExplicit => {
                Some(false)
            }
            IndexedSourceSurface::FormatCapture => Some(true),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::RenameResolver;

    #[test]
    fn validates_supported_new_names() {
        let cases = [
            ("value", true, "ordinary identifier"),
            ("_value", true, "leading underscore identifier"),
            ("r#type", true, "raw keyword identifier"),
            ("_", false, "wildcard is not a binding name"),
            ("r#_", false, "raw wildcard is not a binding name"),
            ("type", true, "presentation adds raw syntax for keywords"),
            ("self", false, "special path segment is not renameable"),
            ("", false, "empty replacement is not an identifier"),
        ];

        for (input, expected, message) in cases {
            assert_eq!(
                RenameResolver::<'_, '_>::is_supported_new_name(input),
                expected,
                "{message}"
            );
        }
    }
}
