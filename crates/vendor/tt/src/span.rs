//! Adapted from rust-analyzer's `span` crate.
//!
//! Token provenance and syntax-context types for macro expansion.
//!
//! These types intentionally model only the subset of rust-analyzer's `span`
//! module that `tt`, `mbe`, and the token-tree syntax bridge need.

use std::{fmt, mem::MaybeUninit};

pub use parser::Edition;
pub use text_size::{TextRange, TextSize};
use wincode::{
    ReadError, ReadResult, SchemaRead, SchemaWrite, TypeMeta, WriteResult,
    config::ConfigCore,
    io::{Reader, Writer},
};

/// Where a macro token came from, independent of where expanded syntax places it.
///
/// The anchor identifies the input. Most tokens address a table of source occurrences.
/// Expander inputs use byte offsets from the start of the item for file declarations
/// and from the start of the file for block-local functions.
#[derive(Clone, Copy, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub struct Span {
    pub origins: TokenOrigins,
    pub anchor: SpanAnchor,
    pub ctx: SyntaxContext,
}

impl Span {
    /// Recover the expander's byte range. This is relative to the item for `ExpanderInput`
    /// and already in file coordinates for `LocalExpanderInput`. A template can reorder tokens,
    /// so a synthetic endpoint or an end preceding the start has no single written range.
    pub fn expander_input_range(self) -> Option<TextRange> {
        if !matches!(
            self.anchor.owner,
            TokenOwner::ExpanderInput(_) | TokenOwner::LocalExpanderInput(_)
        ) {
            return None;
        }
        let start = self.origins.first();
        let end = self.origins.last()?;
        (start <= end).then(|| TextRange::new(start.into(), end.into()))
    }

    /// Assign the defining crate of a template's synthesized `$crate` token. Keep an existing
    /// assignment when that token was forwarded into another macro's template.
    pub fn bind_dollar_crate(&mut self, package: u32, target: u32) {
        if self.dollar_crate().is_none() {
            self.anchor.package = package;
            self.anchor.owner = TokenOwner::DollarCrate(target);
        }
    }

    pub fn dollar_crate(self) -> Option<(u32, u32)> {
        match self.anchor.owner {
            TokenOwner::DollarCrate(target) => Some((self.anchor.package, target)),
            _ => None,
        }
    }
}

impl fmt::Debug for Span {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Span")
            .field("origins", &self.origins)
            .field("anchor", &self.anchor)
            .field("ctx", &self.ctx)
            .finish()
    }
}

/// Written tokens of one declaration passed to an expander. File declarations use
/// item-relative ranges so moving them leaves their tokens unchanged. Block-local
/// functions use the file ranges from the open body.
#[derive(Clone, Copy)]
pub struct ExpanderInputSource(SpanAnchor);

impl ExpanderInputSource {
    /// Block-local functions are read from the open body in file coordinates.
    /// They have no owner in the file's declaration table.
    pub fn local_function(package: u32, file: u32, start: u32, edition: Edition) -> Self {
        Self(SpanAnchor {
            owner: TokenOwner::LocalExpanderInput(start),
            package,
            file_id: EditionedFileId::new(file, edition),
        })
    }

    pub fn new(package: u32, file: u32, owner: u32, edition: Edition) -> Self {
        Self(SpanAnchor {
            owner: TokenOwner::ExpanderInput(owner),
            package,
            file_id: EditionedFileId::new(file, edition),
        })
    }

    pub fn span(self, range: TextRange) -> Span {
        Span {
            origins: TokenOrigins {
                first: range.start().into(),
                last: Some(range.end().into()),
            },
            anchor: self.0,
            ctx: SyntaxContext::root(self.0.file_id.edition()),
        }
    }
}

/// Describes what a macro token's anchor identifies. Body inputs use the table for one expansion
/// request. Declaration inputs can be reopened through the file's owner table. A synthesized
/// `$crate` carries a crate identity directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub enum TokenOwner {
    /// The number is a declaration source owner. Token origin IDs select entries within it.
    Declaration(u32),
    /// Token origin IDs select entries in the macro invocation's transient input map.
    /// The caller must keep that map alongside any expansion that still refers to it.
    Body,
    /// Byte endpoints relative to the start of this declaration source owner.
    ExpanderInput(u32),
    /// File byte endpoints for a block-local function identified by its start.
    LocalExpanderInput(u32),
    /// A synthesized `$crate` token. The anchor's package and this target ID select its
    /// defining crate. It does not address a physical source table.
    DollarCrate(u32),
    /// An input to a nested item macro. The call keeps both its original token origin
    /// and the ID of the copy in the parent expansion until its output is collected.
    Forwarded,
}

/// Two compact endpoints interpreted by the span's anchor. Most inputs use occurrence IDs.
/// Only [`ExpanderInputSource`] writes byte ranges, read through [`Span::expander_input_range`].
///
/// For example, the parser may join two `:` punctuation tokens into `::`. The two IDs locate
/// their original ranges; covering those ranges gives the physical span of the joined token.
/// The endpoints need not be consecutive or numerically increasing, and they do not describe
/// all the entries between them.
///
/// A single table entry uses the same ID for both endpoints. A synthetic token keeps a first
/// ID for provenance but has no last endpoint, so readers cannot resolve it to editable input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub struct TokenOrigins {
    first: u32,
    last: Option<u32>,
}

impl TokenOrigins {
    pub fn single(source: u32) -> Self {
        Self {
            first: source,
            last: Some(source),
        }
    }

    pub fn synthetic(source: u32) -> Self {
        Self {
            first: source,
            last: None,
        }
    }

    pub fn first(self) -> u32 {
        self.first
    }

    pub fn last(self) -> Option<u32> {
        self.last
    }

    /// Keep the endpoints of a combined token or syntax range. The caller must first check that
    /// both origins belong to the same input table. A synthetic endpoint keeps the result
    /// synthetic rather than turning generated punctuation into an editable range.
    pub fn join(self, right: Self) -> Self {
        Self {
            first: self.first,
            last: self.last.and(right.last),
        }
    }

    // The compact token codec stores two integers as a starting ID and a wrapping delta.
    // These operations are private to storage; the delta is not a source length.
    pub(crate) fn encoded_width(self) -> u32 {
        self.last
            .map_or(0, |last| last.wrapping_add(1).wrapping_sub(self.first))
    }
    pub(crate) fn from_encoded(first: u32, width: u32) -> Self {
        Self {
            first,
            last: Some(first.wrapping_add(width).wrapping_sub(1)),
        }
    }
    pub(crate) fn shifted(self, offset: u32) -> Self {
        Self {
            first: self.first.wrapping_add(offset),
            last: self.last.map(|last| last.wrapping_add(offset)),
        }
    }
}

/// A token's canonical source file and the package that supplied it.
///
/// Expansion can mix tokens from several packages. Keep the package context even when two
/// packages share the same canonical file.
/// Together with `owner`, this selects the coordinate system for [`TokenOrigins`].
/// Matching numeric occurrence IDs without matching their anchors does not establish shared origin.
#[derive(Clone, Copy, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub struct SpanAnchor {
    pub owner: TokenOwner,
    pub package: u32,
    pub file_id: EditionedFileId,
}

impl fmt::Debug for SpanAnchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SpanAnchor")
            .field(&self.owner)
            .field(&self.package)
            .field(&self.file_id)
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EditionedFileId(u32);

impl EditionedFileId {
    const EDITION_BITS_OFFSET: u32 = 24;
    const FILE_ID_MASK: u32 = 0x00ff_ffff;

    pub const fn new(raw_file_id: u32, edition: Edition) -> Self {
        assert!(
            raw_file_id <= Self::FILE_ID_MASK,
            "file id exceeds macro span storage"
        );
        Self((raw_file_id & Self::FILE_ID_MASK) | ((edition as u32) << Self::EDITION_BITS_OFFSET))
    }

    pub const fn as_u32(self) -> u32 {
        self.0
    }

    pub const fn raw_file_id(self) -> u32 {
        self.0 & Self::FILE_ID_MASK
    }

    pub const fn edition(self) -> Edition {
        let edition = (self.0 >> Self::EDITION_BITS_OFFSET) as u8;
        match edition {
            0 => Edition::Edition2015,
            1 => Edition::Edition2018,
            2 => Edition::Edition2021,
            3 => Edition::Edition2024,
            _ => panic!("invalid edition encoded in file id"),
        }
    }
}

unsafe impl<C: ConfigCore> SchemaWrite<C> for EditionedFileId {
    type Src = EditionedFileId;

    const TYPE_META: TypeMeta = <u32 as SchemaWrite<C>>::TYPE_META;

    fn size_of(src: &Self::Src) -> WriteResult<usize> {
        <u32 as SchemaWrite<C>>::size_of(&src.0)
    }

    fn write(writer: impl Writer, src: &Self::Src) -> WriteResult<()> {
        <u32 as SchemaWrite<C>>::write(writer, &src.0)
    }
}

unsafe impl<'de, C: ConfigCore> SchemaRead<'de, C> for EditionedFileId {
    type Dst = EditionedFileId;

    const TYPE_META: TypeMeta = <u32 as SchemaRead<'de, C>>::TYPE_META;

    fn read(reader: impl Reader<'de>, dst: &mut MaybeUninit<Self::Dst>) -> ReadResult<()> {
        let raw = <u32 as SchemaRead<'de, C>>::get(reader)?;
        let edition = (raw >> EditionedFileId::EDITION_BITS_OFFSET) as u8;
        if crate::wincode_adapters::decode_edition_tag(edition).is_none() {
            return Err(ReadError::InvalidValue(
                "invalid edition encoded in file id",
            ));
        }

        dst.write(EditionedFileId(raw));
        Ok(())
    }
}

impl fmt::Debug for EditionedFileId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("EditionedFileId")
            .field(&self.as_u32())
            .field(&self.edition())
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, SchemaRead, SchemaWrite)]
pub struct SyntaxContext {
    #[wincode(with = "crate::wincode_adapters::EditionCodec")]
    edition: Edition,
}

impl SyntaxContext {
    pub const fn root(edition: Edition) -> Self {
        Self { edition }
    }

    pub const fn edition(self) -> Edition {
        self.edition
    }
}

impl fmt::Debug for SyntaxContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SyntaxContext").field(&self.edition).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::{Edition, EditionedFileId, SyntaxContext};

    #[test]
    fn written_expander_ranges_require_ordered_source_endpoints() {
        use std::ops::Range;

        use super::{ExpanderInputSource, Span, TextRange, TokenOrigins};
        let source = ExpanderInputSource::new(1, 2, 3, Edition::Edition2024);
        let first = source.span(TextRange::new(2.into(), 6.into()));
        let second = source.span(TextRange::new(9.into(), 12.into()));
        for (origins, expected) in [
            (first.origins, Some(2..6)),
            (first.origins.join(second.origins), Some(2..12)),
            (second.origins.join(first.origins), None),
            (TokenOrigins::synthetic(2), None),
        ] {
            let token = Span { origins, ..first };
            assert_eq!(
                token.expander_input_range().map(Range::<u32>::from),
                expected
            );
        }
    }

    #[test]
    fn wincode_preserves_syntax_context_edition() {
        let ctx = SyntaxContext::root(Edition::Edition2015);

        let bytes = wincode::serialize(&ctx).expect("syntax context should serialize");
        let decoded: SyntaxContext =
            wincode::deserialize(&bytes).expect("syntax context should deserialize");

        assert_eq!(decoded, ctx);
    }

    #[test]
    fn wincode_rejects_invalid_syntax_context_edition() {
        let invalid_edition = wincode::serialize(&4_u8).expect("tag should serialize");
        let decoded: wincode::ReadResult<SyntaxContext> = wincode::deserialize(&invalid_edition);

        assert!(matches!(
            decoded,
            Err(wincode::ReadError::InvalidValue("invalid Rust edition tag"))
        ));
    }

    #[test]
    fn wincode_rejects_invalid_file_id_edition() {
        let invalid_file_id = wincode::serialize(&(4_u32 << EditionedFileId::EDITION_BITS_OFFSET))
            .expect("file id should serialize");
        let decoded: wincode::ReadResult<EditionedFileId> = wincode::deserialize(&invalid_file_id);

        assert!(matches!(
            decoded,
            Err(wincode::ReadError::InvalidValue(
                "invalid edition encoded in file id"
            ))
        ));
    }
}
