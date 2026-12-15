//! Conversion between rust-glancer syntax trees and macro token trees.
//!
//! Macro expansion should not be lowered through source text. The bridge below feeds token trees
//! directly into the parser and then builds a frozen syntax tree from parser events and known token
//! text. This preserves token jointness and allows special tokens such as `$crate` to remain
//! syntax-level facts instead of string rendering conventions.

use std::{cell::OnceCell, collections::HashMap};

pub use parser::TopEntryPoint;
use parser::{Edition, SyntaxKind, T};
use rg_syntax::{
    AstNode as _, GeneratedSyntaxBuilder, NodeOrToken, Parse, SyntaxNode, SyntaxToken, TextRange,
    TextSize, ast,
};
use smol_str::SmolStr;

use crate::{
    span::{EditionedFileId, Span, SpanAnchor, SyntaxContext, TokenOrigins, TokenOwner},
    tt::{
        self, DelimiterKind, Leaf, Spacing, TokenTree, TokenTreesView, buffer::Cursor,
        symbol::Symbol,
    },
};

/// Mapping from offsets in generated syntax back to input-token provenance.
///
/// There are two coordinate systems here. The parser assigns byte offsets in its temporary
/// expanded tree; each token's [`Span`] still contains occurrence IDs from its input. This map
/// connects them without treating an occurrence ID as an offset. Resolving the resulting token
/// origin to a physical source range is a separate step.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExpansionSpanMap {
    spans: Vec<ExpansionSpan>,
}

impl ExpansionSpanMap {
    pub fn map_spans(&mut self, mut map: impl FnMut(Span) -> Span) {
        for span in &mut self.spans {
            span.origin = map(span.origin);
        }
    }

    pub fn entries(&self) -> impl Iterator<Item = (TextSize, Span)> + '_ {
        self.spans.iter().map(|span| (span.end, span.origin))
    }

    /// Find the non-trivia parser tokens overlapping a range, with their full token ranges.
    /// Looking them up by offset avoids revisiting a large syntax node for each of its names.
    /// Each start comes from the previous token's end, so skip trivia only after computing
    /// the ranges. Copy IDs depend on those starts matching the actual syntax tokens.
    pub fn token_spans(&self, range: TextRange) -> impl Iterator<Item = (TextRange, Span)> + '_ {
        let first = self.spans.partition_point(|span| span.end <= range.start());
        let start = first
            .checked_sub(1)
            .map_or(TextSize::default(), |previous| self.spans[previous].end);
        self.spans[first..]
            .iter()
            .scan(start, |start, span| {
                let token = TextRange::new(*start, span.end);
                *start = span.end;
                Some((token, span))
            })
            .take_while(move |(token, _)| token.start() < range.end())
            .filter_map(|(token, span)| (!span.is_trivia).then_some((token, span.origin)))
    }

    /// Attribute a generated range to one input owner and syntax context. A range such as
    /// `module::$name` can mix a template qualifier with an argument, so it has no single origin
    /// even when `$name` alone does. A returned origin can still be synthetic; it does not by
    /// itself prove that the range is an editable occurrence in the invocation.
    pub fn span_for_range(&self, range: TextRange) -> Option<Span> {
        let first = self.spans.partition_point(|span| span.end <= range.start());
        let last = self.spans.partition_point(|span| span.end < range.end());
        let mut origin = self.spans.get(first)?.origin;
        // A compound range is attributable only when all of its tokens share an input owner
        // and syntax context. A template prefix cannot borrow a substituted name's location.
        for span in self.spans.get(first..=last.max(first))? {
            let token = span.origin;
            if token.anchor != origin.anchor || token.ctx != origin.ctx {
                return None;
            }
            origin.origins = origin.origins.join(token.origins);
        }
        Some(origin)
    }

    fn push(&mut self, end: TextSize, origin: Span, is_trivia: bool) {
        self.spans.push(ExpansionSpan {
            end,
            origin,
            is_trivia,
        });
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExpansionSpan {
    end: TextSize,
    origin: Span,
    is_trivia: bool,
}

/// Attaches source ownership and syntax context to occurrence IDs allocated by the caller.
///
/// The factory does not allocate IDs or record byte positions. File lowering supplies IDs from
/// its declaration owner; transient macro inputs use [`TokenSourceMap`]. Keeping the anchor fixed
/// means every token produced by this factory refers to the same input table.
#[derive(Clone, Copy)]
pub struct SpanFactory {
    anchor: SpanAnchor,
    ctx: SyntaxContext,
}

impl SpanFactory {
    pub fn body(package: u32, file_id: u32, edition: Edition) -> Self {
        Self::new(package, file_id, TokenOwner::Body, edition)
    }

    pub fn declaration(package: u32, file_id: u32, owner: u32, edition: Edition) -> Self {
        Self::new(package, file_id, TokenOwner::Declaration(owner), edition)
    }

    fn new(package: u32, file_id: u32, owner: TokenOwner, edition: Edition) -> Self {
        Self {
            anchor: SpanAnchor {
                owner,
                package,
                file_id: EditionedFileId::new(file_id, edition),
            },
            ctx: SyntaxContext::root(edition),
        }
    }

    pub fn span_for(self, source: u32) -> Span {
        Span {
            origins: TokenOrigins::single(source),
            anchor: self.anchor,
            ctx: self.ctx,
        }
    }
}

/// Physical positions of one transient macro input. Expanded syntax carries only references
/// into this table; a cache hit can therefore be paired with the requesting call's positions.
///
/// For a body invocation such as `identity!(value)`, recording assigns IDs to the call and its
/// input tokens in order. Moving the call changes these ranges, while unchanged token structure
/// can keep the same IDs in a cached expansion. This map belongs to that particular input capture;
/// it is not a global table for all tokens marked [`TokenOwner::Body`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenSourceMap {
    sources: Vec<TextRange>,
}

impl TokenSourceMap {
    pub fn record(&mut self, factory: SpanFactory, range: TextRange) -> Span {
        let source = u32::try_from(self.sources.len()).expect("macro input sources fit u32");
        self.sources.push(range);
        factory.span_for(source)
    }

    /// Resolve endpoints only after checking that the token belongs to this input map. The IDs
    /// contain no map identity; callers check the token's anchor and invocation before using them.
    pub fn resolve(&self, origins: TokenOrigins) -> Option<TextRange> {
        let first = *self.sources.get(origins.first() as usize)?;
        let last = *self.sources.get(origins.last()? as usize)?;
        Some(first.cover(last))
    }
}

/// Converts an `rg_syntax` token-tree AST node into the compact token-tree format.
pub fn syntax_node_to_token_tree(
    tree: &ast::TokenTree,
    span_factory: SpanFactory,
    sources: &mut TokenSourceMap,
) -> tt::TopSubtree {
    let mut span_for_range = |range| sources.record(span_factory, range);
    syntax_node_to_token_tree_with_span(tree, &mut span_for_range)
}

/// Converts syntax into token trees with caller-provided source mapping.
///
/// Source files record occurrence IDs, while generated syntax keeps the input tokens' origins.
/// Keeping the mapper at this boundary lets item-tree store token trees without reconstructing
/// temporary source snippets later.
pub fn syntax_node_to_token_tree_with_span(
    tree: &ast::TokenTree,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
) -> tt::TopSubtree {
    let delimiter = delimiter_for(tree, span_for_range);
    let mut builder = tt::TopSubtreeBuilder::new(delimiter);
    push_token_tree_children(&mut builder, tree, span_for_range);
    builder.build()
}

/// Capture a balanced piece of ordinary Rust syntax as macro input. A derive receives an
/// entire declaration rather than an existing token-tree node. Projected fields and types
/// use the same conversion, so their punctuation and source origins survive substitution.
pub fn syntax_range_to_token_tree(
    node: &SyntaxNode,
    range: TextRange,
    root: Span,
    mut span: impl FnMut(TextRange) -> Span,
) -> Option<tt::TopSubtree> {
    let mut builder = tt::TopSubtreeBuilder::new(tt::Delimiter::invisible_spanned(root));
    let mut delimiters = Vec::new();
    let mut token = node.first_token();
    while let Some(current) = token {
        if current.text_range().start() >= range.end() {
            break;
        }
        token = current.next_token();
        if !range.contains_range(current.text_range()) {
            continue;
        }
        let (kind, open) = match current.kind() {
            T!['('] => (DelimiterKind::Parenthesis, true),
            T!['['] => (DelimiterKind::Bracket, true),
            T!['{'] => (DelimiterKind::Brace, true),
            T![')'] => (DelimiterKind::Parenthesis, false),
            T![']'] => (DelimiterKind::Bracket, false),
            T!['}'] => (DelimiterKind::Brace, false),
            _ => {
                let adjacent = token.as_ref().is_some_and(|next| {
                    next.kind().is_punct()
                        && next.text_range().start() == current.text_range().end()
                });
                push_token(&mut builder, &current, &mut span, adjacent);
                continue;
            }
        };
        if open {
            delimiters.push(kind);
            builder.open(kind, span(current.text_range()));
        } else {
            if delimiters.pop() != Some(kind) {
                return None;
            }
            builder.close(span(current.text_range()));
        }
    }
    delimiters.is_empty().then(|| builder.build())
}

/// Parses an expanded token tree without first rendering it to Rust source text.
pub fn token_tree_to_syntax_node(
    tt: &tt::TopSubtree,
    entry_point: TopEntryPoint,
    span_to_edition: &mut dyn FnMut(SyntaxContext) -> Edition,
) -> (Parse<SyntaxNode>, ExpansionSpanMap) {
    let buffer = tt.view().strip_invisible();
    let parser_input = to_parser_input(buffer, span_to_edition, |_, _| {});
    let parser_output = entry_point.parse(&parser_input);
    let mut tree_sink = TtTreeSink::new(buffer.cursor());

    for event in parser_output.iter() {
        match event {
            parser::Step::Token {
                kind,
                n_input_tokens,
            } => tree_sink.token(kind, n_input_tokens),
            parser::Step::FloatSplit { ends_in_dot } => tree_sink.float_split(ends_in_dot),
            parser::Step::Enter { kind } => tree_sink.start_node(kind),
            parser::Step::Exit => tree_sink.finish_node(),
            parser::Step::Error { msg } => tree_sink.error(msg.to_owned()),
        }
    }

    tree_sink.finish()
}

/// The matcher can ask the Rust parser to read several fragments from one group.
/// A lifetime occupies two tokens in a token tree but one in the parser. A
/// delimited group also adds a closing token when passed to the parser.
pub struct FragmentInput<'a> {
    tokens: TokenTreesView<'a>,
    parsed: OnceCell<(parser::Input, Vec<usize>)>,
}

impl<'a> FragmentInput<'a> {
    pub fn new(tokens: TokenTreesView<'a>) -> Self {
        Self {
            tokens,
            parsed: OnceCell::new(),
        }
    }

    /// `remaining` is a suffix of the original group, starting between siblings.
    /// Literal and identifier patterns never need the Rust parser.
    pub fn parse(
        &self,
        entry: &parser::PrefixEntryPoint,
        remaining: TokenTreesView<'a>,
    ) -> parser::Output {
        let (input, offsets) = self.parsed.get_or_init(|| {
            let mut offsets = vec![0; self.tokens.len() + 1];
            let input =
                to_parser_input(self.tokens, &mut SyntaxContext::edition, |tree, parser| {
                    offsets[tree] = parser;
                });
            offsets[self.tokens.len()] = input.len();
            (input, offsets)
        });
        entry.parse(input, offsets[self.tokens.len() - remaining.len()])
    }
}

/// Builds parser input from token trees while preserving punctuation jointness.
fn to_parser_input(
    buffer: TokenTreesView<'_>,
    ctx_edition: &mut dyn FnMut(SyntaxContext) -> Edition,
    mut on_top_level_token: impl FnMut(usize, usize),
) -> parser::Input {
    let mut input = parser::Input::with_capacity(buffer.len());
    let mut current = buffer.cursor();
    let mut context_cache = HashMap::new();

    while !current.eof() {
        if current.is_root() {
            on_top_level_token(current.crossed().len(), input.len());
        }
        let tt = current.token_tree();

        if let Some(TokenTree::Leaf(Leaf::Punct(punct))) = tt
            && punct.char == '\''
        {
            current.bump();
            match current.token_tree() {
                Some(TokenTree::Leaf(Leaf::Ident(ident))) => {
                    input.push(
                        SyntaxKind::LIFETIME_IDENT,
                        edition_for(ident.span.ctx, &mut context_cache, ctx_edition),
                    );
                    current.bump();
                    continue;
                }
                _ => panic!("next token after lifetime quote must be an ident"),
            }
        }

        match tt {
            Some(TokenTree::Leaf(leaf)) => {
                match leaf {
                    Leaf::Literal(lit) => {
                        let kind = match lit.kind {
                            tt::LitKind::Byte => SyntaxKind::BYTE,
                            tt::LitKind::Char => SyntaxKind::CHAR,
                            tt::LitKind::Integer => SyntaxKind::INT_NUMBER,
                            tt::LitKind::Float => SyntaxKind::FLOAT_NUMBER,
                            tt::LitKind::Str | tt::LitKind::StrRaw(_) => SyntaxKind::STRING,
                            tt::LitKind::ByteStr | tt::LitKind::ByteStrRaw(_) => {
                                SyntaxKind::BYTE_STRING
                            }
                            tt::LitKind::CStr | tt::LitKind::CStrRaw(_) => SyntaxKind::C_STRING,
                            tt::LitKind::Err(_) => SyntaxKind::ERROR,
                        };
                        input.push(
                            kind,
                            edition_for(lit.span.ctx, &mut context_cache, ctx_edition),
                        );

                        if kind == SyntaxKind::FLOAT_NUMBER && !lit.text().ends_with('.') {
                            input.was_joint();
                        }
                    }
                    Leaf::Ident(ident) => {
                        let edition = edition_for(ident.span.ctx, &mut context_cache, ctx_edition);
                        match ident.sym.as_str() {
                            "_" => input.push(T![_], edition),
                            text if text.starts_with('\'') => {
                                input.push(SyntaxKind::LIFETIME_IDENT, edition)
                            }
                            _ if ident.is_raw.yes() => input.push(SyntaxKind::IDENT, edition),
                            text => match SyntaxKind::from_keyword(text, edition) {
                                Some(kind) => input.push(kind, edition),
                                None => {
                                    let contextual_keyword =
                                        SyntaxKind::from_contextual_keyword(text, edition)
                                            .unwrap_or(SyntaxKind::IDENT);
                                    input.push_ident(contextual_keyword, edition);
                                }
                            },
                        }
                    }
                    Leaf::Punct(punct) => {
                        let kind = SyntaxKind::from_char(punct.char)
                            .unwrap_or_else(|| panic!("{punct:#?} is not a valid punct"));
                        input.push(
                            kind,
                            edition_for(punct.span.ctx, &mut context_cache, ctx_edition),
                        );
                        if punct.spacing == Spacing::Joint {
                            input.was_joint();
                        }
                    }
                }
                current.bump();
            }
            Some(TokenTree::Subtree(subtree)) => {
                if let Some(kind) = delimiter_token_kind(subtree.delimiter.kind, false) {
                    input.push(
                        kind,
                        edition_for(subtree.delimiter.open.ctx, &mut context_cache, ctx_edition),
                    );
                }
                current.bump();
            }
            None => {
                let subtree = current.end();
                if let Some(kind) = delimiter_token_kind(subtree.delimiter.kind, true) {
                    input.push(
                        kind,
                        edition_for(subtree.delimiter.close.ctx, &mut context_cache, ctx_edition),
                    );
                }
            }
        };
    }

    input
}

fn edition_for(
    ctx: SyntaxContext,
    context_cache: &mut HashMap<SyntaxContext, Edition>,
    ctx_edition: &mut dyn FnMut(SyntaxContext) -> Edition,
) -> Edition {
    *context_cache.entry(ctx).or_insert_with(|| ctx_edition(ctx))
}

fn delimiter_token_kind(kind: DelimiterKind, closing: bool) -> Option<SyntaxKind> {
    match (kind, closing) {
        (DelimiterKind::Parenthesis, false) => Some(T!['(']),
        (DelimiterKind::Parenthesis, true) => Some(T![')']),
        (DelimiterKind::Brace, false) => Some(T!['{']),
        (DelimiterKind::Brace, true) => Some(T!['}']),
        (DelimiterKind::Bracket, false) => Some(T!['[']),
        (DelimiterKind::Bracket, true) => Some(T![']']),
        (DelimiterKind::Invisible, _) => None,
    }
}

struct TtTreeSink<'a> {
    cursor: Cursor<'a>,
    inner: GeneratedSyntaxBuilder,
    token_map: ExpansionSpanMap,
}

impl<'a> TtTreeSink<'a> {
    fn new(cursor: Cursor<'a>) -> Self {
        Self {
            cursor,
            inner: GeneratedSyntaxBuilder::new(),
            token_map: ExpansionSpanMap::default(),
        }
    }

    fn finish(self) -> (Parse<SyntaxNode>, ExpansionSpanMap) {
        (self.inner.finish(), self.token_map)
    }

    fn float_split(&mut self, has_pseudo_dot: bool) {
        let (text, span) = match self.cursor.token_tree() {
            Some(TokenTree::Leaf(Leaf::Literal(lit))) if lit.kind == tt::LitKind::Float => {
                (lit.to_string(), lit.span)
            }
            tt => unreachable!("{tt:?}"),
        };

        let Some((left, right)) = text.split_once('.') else {
            // `value.1e3` looks like field access to the parser, but the float has no dot to
            // split. Preserve it as an error and close the nodes the parser expected us to fill.
            self.error("illegal float literal".to_owned());
            self.inner.start_node(SyntaxKind::ERROR);
            self.push_token(SyntaxKind::FLOAT_NUMBER, &text, span);
            self.inner.finish_node();
            self.inner.finish_node();
            if !has_pseudo_dot {
                self.inner.finish_node();
            }
            self.cursor.bump();
            return;
        };
        assert!(!left.is_empty());

        self.inner.start_node(SyntaxKind::NAME_REF);
        self.push_token(SyntaxKind::INT_NUMBER, left, span);
        self.inner.finish_node();

        // The parser split a single float token into field-access syntax. The original event stream
        // has already accounted for one synthetic node exit, so the sink mirrors that shape here.
        self.inner.finish_node();

        self.push_token(SyntaxKind::DOT, ".", span);

        if has_pseudo_dot {
            assert!(right.is_empty(), "{left}.{right}");
        } else {
            assert!(!right.is_empty(), "{left}.{right}");
            self.inner.start_node(SyntaxKind::NAME_REF);
            self.push_token(SyntaxKind::INT_NUMBER, right, span);
            self.inner.finish_node();
            self.inner.finish_node();
        }

        self.cursor.bump();
    }

    fn token(&mut self, kind: SyntaxKind, mut n_tokens: u8) {
        if kind == SyntaxKind::LIFETIME_IDENT {
            n_tokens = 2;
        }

        let mut text = String::new();
        let mut combined_span = None;
        let mut last_two = self.cursor.peek_two_leaves();

        for _ in 0..n_tokens {
            if self.cursor.eof() {
                break;
            }
            last_two = self.cursor.peek_two_leaves();
            let (token_text, span) = self.next_token_text();
            text.push_str(token_text.as_str());
            combined_span = Some(match combined_span {
                None => span,
                Some(prev_span) => Self::merge_spans(prev_span, span),
            });
        }

        let span = combined_span.expect("parser token should consume at least one token tree");
        self.push_token(kind, text.as_str(), span);

        // The syntax tree stores token text in one contiguous string. Add a small amount of trivia
        // after non-joint tokens so materializing that text does not merge neighboring tokens into a
        // different token stream.
        if let Some([current, next]) = last_two
            && Self::needs_space_after(&current, &next)
        {
            self.push_token(SyntaxKind::WHITESPACE, " ", *current.span());
        }
    }

    fn push_token(&mut self, kind: SyntaxKind, text: &str, origin: Span) {
        // Record one span for every token written to the syntax tree, including inserted spaces
        // and the pieces of a split float. The map reconstructs token starts from these ends.
        self.inner.token(kind, text);
        self.token_map
            .push(self.inner.current_offset(), origin, kind.is_trivia());
    }

    fn next_token_text(&mut self) -> (SmolStr, Span) {
        match self.cursor.token_tree() {
            Some(TokenTree::Leaf(Leaf::Ident(ident))) => {
                let text = if ident.is_raw.yes() {
                    SmolStr::new(format!("r#{}", ident.sym))
                } else {
                    SmolStr::new(ident.sym.as_str())
                };
                self.cursor.bump();
                (text, ident.span)
            }
            Some(TokenTree::Leaf(Leaf::Punct(punct))) => {
                let mut bytes = [0; 4];
                let text = SmolStr::new_inline(punct.char.encode_utf8(&mut bytes));
                self.cursor.bump();
                (text, punct.span)
            }
            Some(TokenTree::Leaf(Leaf::Literal(lit))) => {
                let text = SmolStr::new(lit.to_string().as_str());
                self.cursor.bump();
                (text, lit.span)
            }
            Some(TokenTree::Subtree(subtree)) => {
                self.cursor.bump();
                let Some(text) = Self::delimiter_token_text(subtree.delimiter.kind, false) else {
                    return self.next_token_text();
                };
                (SmolStr::new_inline(text), subtree.delimiter.open)
            }
            None => {
                let subtree = self.cursor.end();
                let Some(text) = Self::delimiter_token_text(subtree.delimiter.kind, true) else {
                    return self.next_token_text();
                };
                (SmolStr::new_inline(text), subtree.delimiter.close)
            }
        }
    }

    fn start_node(&mut self, kind: SyntaxKind) {
        self.inner.start_node(kind);
    }

    fn finish_node(&mut self) {
        self.inner.finish_node();
    }

    fn error(&mut self, error: String) {
        self.inner.error(error);
    }

    fn merge_spans(left: Span, right: Span) -> Span {
        Span {
            origins: if left.ctx == right.ctx && left.anchor == right.anchor {
                left.origins.join(right.origins)
            } else {
                left.origins
            },
            anchor: left.anchor,
            ctx: left.ctx,
        }
    }

    fn needs_space_after(current: &Leaf, next: &Leaf) -> bool {
        match current {
            Leaf::Punct(punct) => {
                punct.spacing == Spacing::Alone
                    && punct.char != ';'
                    && !matches!(next, Leaf::Punct(next) if next.char == '\'')
            }
            Leaf::Ident(_) | Leaf::Literal(_) => true,
        }
    }

    fn delimiter_token_text(kind: DelimiterKind, closing: bool) -> Option<&'static str> {
        match (kind, closing) {
            (DelimiterKind::Parenthesis, false) => Some("("),
            (DelimiterKind::Parenthesis, true) => Some(")"),
            (DelimiterKind::Brace, false) => Some("{"),
            (DelimiterKind::Brace, true) => Some("}"),
            (DelimiterKind::Bracket, false) => Some("["),
            (DelimiterKind::Bracket, true) => Some("]"),
            (DelimiterKind::Invisible, _) => None,
        }
    }
}

fn push_nested_token_tree(
    builder: &mut tt::TopSubtreeBuilder,
    tree: &ast::TokenTree,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
) {
    let delimiter = delimiter_for(tree, span_for_range);
    builder.open(delimiter.kind, delimiter.open);
    push_token_tree_children(builder, tree, span_for_range);
    builder.close(delimiter.close);
}

fn push_token_tree_children(
    builder: &mut tt::TopSubtreeBuilder,
    tree: &ast::TokenTree,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
) {
    let left = tree.left_delimiter_token().map(|token| token.text_range());
    let right = tree.right_delimiter_token().map(|token| token.text_range());
    let children = tree.token_trees_and_tokens().collect::<Vec<_>>();

    for (index, child) in children.iter().enumerate() {
        match child {
            NodeOrToken::Node(tree) => push_nested_token_tree(builder, tree, span_for_range),
            NodeOrToken::Token(token)
                if Some(token.text_range()) == left || Some(token.text_range()) == right => {}
            NodeOrToken::Token(token) => {
                let joint_with_next =
                    next_punctuation_is_adjacent(token, &children[index.saturating_add(1)..]);
                push_token(builder, token, span_for_range, joint_with_next);
            }
        }
    }
}

fn next_punctuation_is_adjacent(
    token: &SyntaxToken,
    following: &[NodeOrToken<ast::TokenTree, SyntaxToken>],
) -> bool {
    if !token.kind().is_punct() {
        return false;
    }

    for child in following {
        match child {
            NodeOrToken::Token(next_token) if next_token.kind().is_trivia() => continue,
            NodeOrToken::Token(next_token) => {
                return next_token.kind().is_punct()
                    && token.text_range().end() == next_token.text_range().start();
            }
            NodeOrToken::Node(_) => return false,
        }
    }

    false
}

fn delimiter_for(
    tree: &ast::TokenTree,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
) -> tt::Delimiter {
    let Some(left) = tree.left_delimiter_token() else {
        return tt::Delimiter::invisible_spanned(span_for_range(tree.syntax().text_range()));
    };
    let Some(right) = tree.right_delimiter_token() else {
        return tt::Delimiter::invisible_spanned(span_for_range(tree.syntax().text_range()));
    };

    let kind = match left.kind() {
        T!['('] => DelimiterKind::Parenthesis,
        T!['{'] => DelimiterKind::Brace,
        T!['['] => DelimiterKind::Bracket,
        _ => DelimiterKind::Invisible,
    };

    tt::Delimiter {
        open: span_for_range(left.text_range()),
        close: span_for_range(right.text_range()),
        kind,
    }
}

fn push_token(
    builder: &mut tt::TopSubtreeBuilder,
    token: &SyntaxToken,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
    joint_with_next: bool,
) {
    let kind = token.kind();
    if kind.is_trivia() {
        return;
    }

    if matches!(
        kind,
        SyntaxKind::INNER_DOC_COMMENT | SyntaxKind::OUTER_DOC_COMMENT
    ) {
        // Macro input sees doc comments as attributes. Keep one source span for the desugared
        // tokens so expanded documentation still maps back to the original comment.
        let span = span_for_range(token.text_range());
        let text = &token.text()[3..];
        let text = if token.text().starts_with("/*") {
            text.strip_suffix("*/").unwrap_or(text)
        } else {
            text
        };
        let punct = |char| {
            Leaf::Punct(tt::Punct {
                char,
                spacing: Spacing::Alone,
                span,
            })
        };
        builder.push(punct('#'));
        if kind == SyntaxKind::INNER_DOC_COMMENT {
            builder.push(punct('!'));
        }
        builder.open(DelimiterKind::Bracket, span);
        builder.push(Leaf::Ident(tt::Ident::new("doc", span)));
        builder.push(punct('='));
        // Macro matchers compare literal spelling, so keep doc text raw. Choose enough delimiter
        // hashes to allow quotes and hashes inside the comment.
        let mut num_of_hashes = 0;
        let mut count = 0;
        for ch in text.chars() {
            count = match ch {
                '"' => 1,
                '#' if count > 0 => count + 1,
                _ => 0,
            };
            num_of_hashes = num_of_hashes.max(count);
        }
        builder.push(Leaf::Literal(tt::Literal::new_no_suffix(
            text,
            span,
            tt::LitKind::StrRaw(num_of_hashes),
        )));
        builder.close(span);
    } else if kind == SyntaxKind::LIFETIME_IDENT {
        push_lifetime(builder, token, span_for_range);
    } else if kind.is_any_identifier() || kind == T![_] {
        builder.push(Leaf::Ident(tt::Ident::new(
            token.text(),
            span_for_range(token.text_range()),
        )));
    } else if kind.is_literal() {
        builder.push(Leaf::Literal(tt::token_to_literal(
            token.text(),
            span_for_range(token.text_range()),
        )));
    } else if kind.is_punct() {
        push_punct_token(builder, token, span_for_range, joint_with_next);
    }
}

fn push_lifetime(
    builder: &mut tt::TopSubtreeBuilder,
    token: &SyntaxToken,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
) {
    let range = token.text_range();
    let apostrophe = TextRange::at(range.start(), TextSize::of('\''));
    builder.push(Leaf::Punct(tt::Punct {
        char: '\'',
        spacing: Spacing::Joint,
        span: span_for_range(apostrophe),
    }));
    builder.push(Leaf::Ident(tt::Ident {
        sym: Symbol::new(token.text().trim_start_matches('\'')),
        span: span_for_range(TextRange::new(
            range.start() + TextSize::of('\''),
            range.end(),
        )),
        is_raw: tt::IdentIsRaw::No,
    }));
}

fn push_punct_token(
    builder: &mut tt::TopSubtreeBuilder,
    token: &SyntaxToken,
    span_for_range: &mut dyn FnMut(TextRange) -> Span,
    joint_with_next: bool,
) {
    let mut offset = token.text_range().start();
    let chars = token.text().chars().collect::<Vec<_>>();
    for (index, char) in chars.iter().copied().enumerate() {
        let len = TextSize::of(char);
        let spacing = if index + 1 != chars.len() || joint_with_next {
            Spacing::Joint
        } else {
            Spacing::Alone
        };
        builder.push(Leaf::Punct(tt::Punct {
            char,
            spacing,
            span: span_for_range(TextRange::at(offset, len)),
        }));
        offset += len;
    }
}
