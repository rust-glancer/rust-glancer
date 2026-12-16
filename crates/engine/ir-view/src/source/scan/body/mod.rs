//! Source scanning over lowered bodies.
//!
//! Body IR owns the structural body and its source facts. The indexed view owns the editor-facing
//! interpretation: which node is under a cursor, which spelling is a reference, and which source
//! shape can accept completion. Keeping the scanners here prevents those query concepts from
//! becoming part of Body IR's storage API.
//!
//! The scanners cover point selection, request-local scope recovery, and whole-file occurrence
//! collection over the same body:
//!
//! ```text
//! user.na$0                     select a receiver and member prefix
//! Iterator<It$0 = u8>          select a trait binding and its lexical scope
//! break 'in$0                  rebuild enclosing label targets
//! fn local<T>(value: T) {}     retain the local item's generic owner for `T`
//! let user = input; use(user)  retain every declaration and reference
//! ```

mod cursor;
mod declarations;
mod dot_completion_site;
mod label;
mod path_completion_site;
mod paths;
mod record_field_completion_site;
mod record_pat_shorthand;
mod sites;
mod source;
mod unqualified_completion_site;
mod walk;

use rg_body_ir::{BodyMacroCallData, BodyReader, BodySourceStore, BodyView};
use rg_ir_model::{
    BindingId, BodyRef, CrateRef, ExprId, FieldKey, FileId, GenericDefRef, LocalDefRef, Path,
    ScopeId, SourceId, SourceLocation, Span, identity::DeclarationRef,
};
use rg_item_tree::TypeRef;
use rg_semantic_ir::SourceSelection;
use rg_source::ReadError;

pub(crate) use self::{cursor::BodyCursorScanner, source::BodySourceScanner};
use crate::source::IndexedSourceSurface;

/// Finds completion sites in the bodies that can contain the cursor.
pub(crate) struct BodyCompletionScanner<'txn, 'db> {
    body_ir: &'txn BodyReader<'db>,
    crate_ref: CrateRef,
    file_id: FileId,
    offset: u32,
}

impl<'txn, 'db> BodyCompletionScanner<'txn, 'db> {
    pub(crate) fn new(
        body_ir: &'txn BodyReader<'db>,
        crate_ref: CrateRef,
        file_id: FileId,
        offset: u32,
    ) -> Self {
        Self {
            body_ir,
            crate_ref,
            file_id,
            offset,
        }
    }

    /// An attribute can rewrite a whole impl. Each method then points at the attribute
    /// for navigation, but its expressions can come from anywhere in the input.
    /// Keep all matching bodies and let the individual scans check the spelling at the cursor.
    fn bodies(&self, owner_start: Option<u32>) -> Result<Vec<(BodyRef, BodyView<'_>)>, ReadError> {
        // For incomplete syntax the indexed body can end before the cursor.
        // The recovered declaration start still selects its owner in that case.
        let selection = SourceSelection::at(self.file_id, owner_start.unwrap_or(self.offset));
        let mut bodies = self.body_ir.bodies(self.crate_ref, selection)?;
        bodies.retain(|(_, body)| {
            let source = body.source();
            source.file_id == self.file_id
                && (body.source_bounds().touches(self.offset)
                    || owner_start == Some(source.span.start))
        });
        Ok(bodies)
    }
}

/// Source site selected for a dot-completion query.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DotCompletionSite {
    pub body: BodyRef,
    pub receiver: ExprId,
    pub scope: ScopeId,
    /// Written receiver range before the dot. Copied receivers may include trailing trivia.
    pub receiver_span: Span,
    /// Member-name prefix already typed after the dot.
    ///
    /// For a bare dot, this is an empty span at the completion offset.
    pub member_prefix_span: Span,
}

/// Source site selected for a qualified-path completion query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathCompletionSite {
    pub body: BodyRef,
    pub scope: ScopeId,
    /// DefMap-compatible projection used only by the module-scope provider.
    pub module_qualifier: Option<Path>,
    /// Type-shaped projection used only by the associated-item provider.
    pub associated_qualifier: super::AssociatedPathQualifier,
    /// Segment prefix already typed after `::`.
    pub member_prefix_span: Span,
    pub context: BodyQualifiedPathContext,
}

/// A possible associated type binding after its body and lexical scope have been attached.
///
/// Both forms below need the same semantic facts:
///
/// ```text
/// Iterator<It$0 = u8> // `=` makes this an explicit binding
/// Iterator<It$0>      // may become a binding when the user types `=`
/// ```
///
/// `trait_ref` contains the surrounding trait path with associated bindings removed, so resolving
/// `Iterator` does not depend on the incomplete binding. `existing_bindings` contains the other
/// names that completion must not offer again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BodyAssociatedTypeBindingSite {
    pub body: BodyRef,
    pub scope: ScopeId,
    pub trait_ref: TypeRef,
    pub member_prefix_span: Span,
    pub existing_bindings: Vec<String>,
}

impl From<rg_body_ir::BodyAssociatedPathPrefix> for super::AssociatedPathQualifier {
    fn from(prefix: rg_body_ir::BodyAssociatedPathPrefix) -> Self {
        match prefix {
            rg_body_ir::BodyAssociatedPathPrefix::Type(ty) => Self::Type(ty),
            rg_body_ir::BodyAssociatedPathPrefix::QualifiedTrait { self_ty, trait_ref } => {
                Self::QualifiedTrait { self_ty, trait_ref }
            }
        }
    }
}

/// Syntactic role selected for the final segment of a body-qualified path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyQualifiedPathContext {
    Type,
    Value,
    Pattern(PatternCompletionKind),
}

/// Source site selected for an unqualified completion query inside a body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct UnqualifiedCompletionSite {
    pub body: BodyRef,
    pub scope: ScopeId,
    /// Name prefix already typed at the cursor.
    pub member_prefix_span: Span,
    pub member_prefix: String,
    pub context: BodyUnqualifiedNameContext,
    /// Body-local declaration whose generic parameters own this spelling.
    ///
    /// This is absent for ordinary body expressions and annotations, which inherit the enclosing
    /// body's generic owner.
    pub generic_owner: Option<GenericDefRef>,
    /// Binding slot whose inferred type is the expectation for an ambiguous pattern name.
    pub expected_type_binding: Option<BindingId>,
    /// Number of body-wide bindings visible before this source site.
    ///
    /// Bindings are allocated in source order, so this boundary prevents later
    /// `let` declarations from completing before they are in scope.
    pub visible_bindings: usize,
}

/// Type/value interpretation selected by body syntax for an unqualified name.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyUnqualifiedNameContext {
    /// A name in an annotation, such as `Us$0` in `let value: Us$0`.
    Type(super::TypeNamePosition),
    /// A name in an expression, such as `inp$0` in `let value = inp$0`.
    Value,
    /// A name in a constrained const-expression value namespace.
    Const,
    /// A name in pattern syntax, with the source shape that follows the completed path.
    Pattern(PatternCompletionKind),
}

/// Surface syntax that constrains which declarations form a valid pattern path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PatternCompletionKind {
    /// A bare pattern path such as `Sta$0`.
    Name,
    /// A tuple-constructor path such as `Act$0(value)`.
    TupleConstructor,
    /// A record-constructor path such as `Act$0 { field }`.
    RecordConstructor,
}

/// Source site selected for a record-field completion query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordFieldCompletionSite {
    pub body: BodyRef,
    pub scope: ScopeId,
    /// Struct-like path before the record field list.
    pub owner: Path,
    /// Field-name prefix already typed inside the record field list.
    pub member_prefix_span: Span,
    /// Named fields already written in this literal or pattern.
    pub existing_fields: Vec<FieldKey>,
}

/// Lowered source backing a value-namespace reference candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ValueReferenceSource {
    /// Expression-backed reference, e.g. `foo` in `foo()` or `name` in `User { name }`.
    Expr(ExprId),
    /// Path-segment reference without a dedicated expression id, e.g. `Some` in a pattern path.
    Path(Path),
}

/// One body source node that can become an indexed occurrence.
///
/// This is an internal transport shape between structural body scanning and the normalized source
/// facade. It keeps source distinctions such as record shorthand long enough for rename and
/// references to interpret them correctly; analysis code does not consume this enum directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum BodySourceCandidate {
    /// Fallback source for a function body when no narrower body-local node owns the cursor.
    Body {
        body: BodyRef,
        location: SourceLocation,
    },
    /// Local binding introduced by a parameter or pattern, e.g. `user` in `let user = input;`.
    Binding {
        body: BodyRef,
        binding: BindingId,
        name: SourceId,
        file_id: FileId,
        location: SourceLocation,
        surface: IndexedSourceSurface,
    },
    /// Lowered expression node with its useful source spelling, e.g. `id` in `user.id` or `User`
    /// in `model::User { id }`.
    Expr {
        body: BodyRef,
        expr: ExprId,
        name: SourceId,
        file_id: FileId,
        location: SourceLocation,
    },
    /// Macro invocation path written inside a body, e.g. `format` in `format!("{}", value)`.
    MacroCall {
        body: BodyRef,
        definition: LocalDefRef,
        name: SourceId,
        file_id: FileId,
        location: SourceLocation,
    },
    /// An item or member declared in a body-local item store.
    LocalDeclaration {
        declaration: DeclarationRef,
        source: Option<(BodyRef, SourceId)>,
        location: SourceLocation,
    },
    /// Record field key, e.g. `name` in either `User { name: value }` or `User { name }`.
    RecordFieldKey {
        body: BodyRef,
        scope: ScopeId,
        name: SourceId,
        owner: Path,
        key: FieldKey,
        file_id: FileId,
        location: SourceLocation,
        surface: IndexedSourceSurface,
    },
    /// Value-namespace reference, e.g. `user`, `Status::Ready`, or `name` in `User { name }`.
    ValueReference {
        body: BodyRef,
        scope: ScopeId,
        name: SourceId,
        source: ValueReferenceSource,
        file_id: FileId,
        location: SourceLocation,
        surface: IndexedSourceSurface,
    },
    /// Type-namespace path inside a body, e.g. `User` in `let user: User;`.
    TypePath {
        body: BodyRef,
        scope: ScopeId,
        name: SourceId,
        path: Path,
        type_ref: Option<TypeRef>,
        file_id: FileId,
        location: SourceLocation,
    },
}

impl BodySourceCandidate {
    pub(super) fn macro_call(
        body: BodyRef,
        call: &BodyMacroCallData,
        sources: &BodySourceStore,
        file_id: Option<FileId>,
    ) -> Option<Self> {
        let name = sources.source(call.name_location);
        let location = name.location();
        (location.is_exact() && file_id.is_none_or(|file| file == name.file_id)).then_some(
            Self::MacroCall {
                body,
                definition: call.definition,
                name: call.name_location,
                file_id: name.file_id,
                location,
            },
        )
    }

    /// Keep the recorded source ID alongside the physical range. Two expanded names
    /// can share a range, and the ID leads back to each name's own copy.
    pub(crate) fn source_id(&self) -> Option<(BodyRef, SourceId)> {
        match self {
            Self::Body { .. } => None,
            Self::LocalDeclaration { source, .. } => *source,
            Self::Binding { body, name, .. }
            | Self::Expr { body, name, .. }
            | Self::MacroCall { body, name, .. }
            | Self::RecordFieldKey { body, name, .. }
            | Self::ValueReference { body, name, .. }
            | Self::TypePath { body, name, .. } => Some((*body, *name)),
        }
    }

    pub(crate) fn span(&self) -> Span {
        self.location().span
    }

    pub(crate) fn location(&self) -> SourceLocation {
        match self {
            Self::Body { location, .. }
            | Self::Binding { location, .. }
            | Self::Expr { location, .. }
            | Self::MacroCall { location, .. }
            | Self::LocalDeclaration { location, .. }
            | Self::RecordFieldKey { location, .. }
            | Self::ValueReference { location, .. }
            | Self::TypePath { location, .. } => *location,
        }
    }
}
