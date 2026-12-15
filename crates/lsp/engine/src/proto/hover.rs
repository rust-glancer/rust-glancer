use std::fmt::Write as _;

use anyhow::Context as _;
use gen_lsp_types::{Command, Contents, Hover, Location, LocationLink, MarkupContent, MarkupKind};
use rg_analysis::{DocumentationLink, HoverBlock, HoverInfo, NavigationTarget};
use rg_lsp_proto::{HoverActionGroup, HoverNavigation, HoverResult};
use rg_parse::LineIndex;
use rg_std::{Cancelable, UniqueVec};

use crate::proto::{markdown, navigation::SourceLocations, position};

/// Render the hover text and attach editor locations to item links and type actions.
///
/// `line_index` belongs to the hovered document. Destinations may have their own unsaved edits
/// and use the same source view as goto-type-definition.
pub(crate) fn hover(
    info: HoverInfo,
    line_index: &LineIndex,
    sources: &SourceLocations<'_, '_>,
    navigation: HoverNavigation,
    cancellation: &impl Cancelable,
) -> anyhow::Result<Option<HoverResult>> {
    let range = info.range.map(|span| position::range(line_index, span));
    let Some(value) =
        HoverMarkdown::from_blocks(info.blocks, &mut |target| sources.for_target(target))
            .context("render hover blocks")?
            .finish()
    else {
        return Ok(None);
    };
    let hover = Hover {
        contents: Contents::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        }),
        range,
    };

    let mut result = HoverResult {
        hover,
        actions: Vec::new(),
    };
    let use_links = match navigation {
        HoverNavigation::Disabled => return Ok(Some(result)),
        HoverNavigation::Location => false,
        HoverNavigation::LocationLink => true,
    };
    let mut commands = Vec::new();
    let mut seen = UniqueVec::new();
    for ty in info.type_targets {
        rg_std::check_cancel!(cancellation, "hover navigation");
        let Some(location) = sources.for_target(&ty.target)? else {
            continue;
        };
        // Macro expansions and shared source files can give distinct declarations one location.
        if !seen.push(location.clone()) {
            continue;
        }
        let argument = if use_links {
            let range = sources.range(ty.target.file_id, ty.full_span)?;
            serde_json::to_value(LocationLink::new(None, location.uri, range, location.range))?
        } else {
            serde_json::to_value(location)?
        };
        commands.push(Command::new(
            ty.target.name,
            Some(ty.path),
            HoverNavigation::COMMAND.to_owned(),
            Some(vec![argument]),
        ));
    }
    if !commands.is_empty() {
        result.actions.push(HoverActionGroup {
            title: "Go to ".to_owned(),
            commands,
        });
    }
    Ok(Some(result))
}

/// Keeps each resolved declaration's path, signature, and docs together as one hover section.
struct HoverMarkdown {
    sections: Vec<String>,
}

impl HoverMarkdown {
    fn from_blocks(
        blocks: Vec<HoverBlock>,
        location: &mut impl FnMut(&NavigationTarget) -> anyhow::Result<Option<Location>>,
    ) -> anyhow::Result<Self> {
        let mut sections = Vec::new();
        for block in blocks {
            let mut block_sections = Vec::new();
            // Hover clients can collapse the space between adjacent code blocks. Keep the
            // blank line inside one block so the path is visibly separated from the signature.
            let declaration = match (block.path, block.signature) {
                (Some(path), Some(signature)) => Some(format!("{path}\n\n{signature}")),
                (path, signature) => path.or(signature),
            };
            if let Some(declaration) = declaration {
                block_sections.push(format!("```rust\n{declaration}\n```"));
            }
            if let Some(ty) = block.ty {
                block_sections.push(format!("```text\nType: {ty}\n```"));
            }
            if let Some(docs) = block.docs {
                // Link ranges belong to the original docs. Rewrite them before normalizing
                // rustdoc fences, which can remove lines and change every following offset.
                let docs = Self::linked_docs(&docs, &block.doc_links, location)
                    .context("render hover source links")?;
                if let Some(docs) = markdown::render_rustdoc_markdown(&docs) {
                    block_sections.push(docs);
                }
            }
            if !block_sections.is_empty() {
                sections.push(block_sections.join("\n\n"));
            }
        }
        Ok(Self { sections })
    }

    /// Replace the discovered item links while copying the rest of the Markdown unchanged.
    ///
    /// For example, `[profile][id]` becomes `[profile](<file:///...#L12,5>)` when its target has
    /// a usable editor location. Otherwise only `profile` remains, without a broken destination.
    fn linked_docs(
        docs: &str,
        links: &[DocumentationLink],
        location: &mut impl FnMut(&NavigationTarget) -> anyhow::Result<Option<Location>>,
    ) -> anyhow::Result<String> {
        let mut rendered = String::with_capacity(docs.len());
        let mut copied_until = 0;
        // The parser supplies non-overlapping links in document order. Copy each gap exactly
        // as written; only the link itself needs rebuilding from its label and destination.
        for link in links {
            rendered.push_str(&docs[copied_until..link.range.start]);
            let label = &docs[link.label.clone()];
            let destination = match &link.target {
                Some(target) => location(target).context("locate documentation declaration")?,
                None => None,
            };
            if let Some(destination) = destination {
                // Both clients open file links with a one-based line fragment. VS Code also
                // consumes the UTF-16 column; Zed uses the line. Angle brackets keep valid URI
                // characters such as parentheses from becoming Markdown delimiters.
                write!(
                    rendered,
                    "[{label}](<{}#L{},{}>)",
                    destination.uri.as_str(),
                    destination.range.start.line + 1,
                    destination.range.start.character + 1
                )
                .expect("string writes should not fail");
            } else {
                rendered.push_str(label);
            }
            copied_until = link.range.end;
        }
        rendered.push_str(&docs[copied_until..]);
        Ok(rendered)
    }

    fn finish(self) -> Option<String> {
        (!self.sections.is_empty()).then(|| self.sections.join("\n\n---\n\n"))
    }
}

#[cfg(test)]
mod tests {
    use rg_analysis::{HoverBlock, SymbolKind};

    use super::HoverMarkdown;

    #[test]
    fn renders_signature_and_docs_as_markdown() {
        let markdown = HoverMarkdown::from_blocks(
            vec![HoverBlock {
                kind: SymbolKind::Struct,
                path: Some("app::User".to_string()),
                signature: Some("pub struct User".to_string()),
                ty: None,
                doc_links: Vec::new(),
                docs: Some("User account.".to_string()),
            }],
            &mut |_| Ok(None),
        )
        .expect("hover should render")
        .finish();

        assert_eq!(
            markdown.as_deref(),
            Some("```rust\napp::User\n\npub struct User\n```\n\nUser account.")
        );
    }

    #[test]
    fn normalizes_rustdoc_docs() {
        let markdown = HoverMarkdown::from_blocks(
            vec![HoverBlock {
                kind: SymbolKind::Function,
                path: None,
                signature: Some("pub fn make_user()".to_string()),
                ty: None,
                doc_links: Vec::new(),
                docs: Some("```rust,no_run\n# use app::User;\nUser::new();\n```".to_string()),
            }],
            &mut |_| Ok(None),
        )
        .expect("hover should render")
        .finish();

        assert_eq!(
            markdown.as_deref(),
            Some("```rust\npub fn make_user()\n```\n\n```rust\nUser::new();\n```")
        );
    }
}
