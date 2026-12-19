//! Entry points written in a Rust file. Cargo chooses the executable, while the test
//! harness needs a name like `parser::tests::empty` relative to the crate root.

use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, FileId, Span};
use rg_ir_view::{display::syntax::SyntaxRenderer, item::path::PathView};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasAttrs as _, HasModuleItem, HasName as _},
};
use rg_text::identifier_text;

use crate::{Analysis, Runnable, RunnableKind};

impl Analysis<'_> {
    /// A file named `alternate.rs` can be loaded by `#[path = "alternate.rs"] mod parser;`.
    /// Ask the module tree for that prefix, then walk only the items in this document.
    pub fn runnables(&self, krate: CrateRef, file: FileId) -> anyhow::Result<Vec<Runnable>> {
        self.run_query("runnables", || {
            let Some(target) = self.workspace.target(krate) else {
                return Ok(Vec::new());
            };
            let package = &self.workspace.packages()[krate.package.0];
            let Some(module) = self.view_db().file_module(krate, file)? else {
                return Ok(Vec::new());
            };
            let Some(segments) =
                PathView::new(self.view_db(), package.edition).module_path_segments(module)?
            else {
                return Ok(Vec::new());
            };
            // libtest omits the crate name. Keep raw prefixes for keywords like r#type.
            let renderer = SyntaxRenderer::new(package.edition);
            let path = segments
                .iter()
                .map(|name| renderer.identifier(name).to_string())
                .collect();

            // Test functions and main can have opposite cfg(test) gates in the same file.
            // Normal analysis often enables test for the whole package.
            let mut options = package.cfg_options.clone();
            options.remove_atom("test");
            for feature in &target.required_features {
                options.insert_key_value("feature", feature);
            }
            let mut collector = RunnableCollector {
                renderer,
                test_cfg: CfgEvaluator::new(&options, true),
                binary_cfg: CfgEvaluator::new(&options, false),
                path,
                entries: Vec::new(),
            };
            let binary = target.kind.supports_cargo_run();
            collector.collect(&self.source_syntax(krate, file)?, binary);
            Ok(collector.entries)
        })
    }
}

struct RunnableCollector<'a> {
    renderer: SyntaxRenderer,
    test_cfg: CfgEvaluator<'a>,
    binary_cfg: CfgEvaluator<'a>,
    path: Vec<String>,
    entries: Vec<Runnable>,
}

impl RunnableCollector<'_> {
    /// Visit module items only. A method or a local function named `main` isn't an entry point.
    fn collect(&mut self, parent: &impl HasModuleItem, binary: bool) {
        for item in parent.items() {
            let (name, kind) = match &item {
                ast::Item::Module(module) if self.test_cfg.is_syntax_enabled(module) => {
                    let (Some(name), Some(items)) = (module.name(), module.item_list()) else {
                        continue;
                    };
                    self.path.push(
                        self.renderer
                            .identifier(identifier_text(&name.text()))
                            .to_string(),
                    );
                    let before = self.entries.len();
                    self.collect(&items, false);
                    let has_tests = self.entries.len() > before;
                    let path = has_tests.then(|| self.path.join("::"));
                    self.path.pop();
                    let Some(path) = path else { continue };
                    (name, RunnableKind::TestModule { path })
                }
                ast::Item::Fn(function) => {
                    let Some(name) = function.name() else {
                        continue;
                    };
                    let Some(kind) = self.function_kind(function, &name, binary) else {
                        continue;
                    };
                    (name, kind)
                }
                _ => continue,
            };
            self.entries.push(Runnable {
                span: Span::from_text_range(item.syntax().text_range()),
                selection_span: Span::from_text_range(name.syntax().text_range()),
                kind,
            });
        }
    }

    fn function_kind(
        &mut self,
        function: &ast::Fn,
        name: &ast::Name,
        binary: bool,
    ) -> Option<RunnableKind> {
        if binary
            && self.path.is_empty()
            && name.text() == "main"
            && self.binary_cfg.is_syntax_enabled(function)
        {
            return Some(RunnableKind::Main);
        }
        if !self.test_cfg.is_syntax_enabled(function) {
            return None;
        }

        // Match both #[test] and attributes like #[tokio::test], including cfg_attr.
        let mut attrs = Vec::new();
        for meta in function.attrs().filter_map(|attr| attr.meta()) {
            CfgEvaluator::collect_active_metas(Some(self.test_cfg), meta, &mut attrs);
        }
        let is_test = attrs.iter().any(|meta| {
            meta.path()
                .and_then(|path| path.segment())
                .and_then(|segment| segment.name_ref())
                .is_some_and(|name| name.text() == "test")
        });
        if !is_test {
            return None;
        }
        self.path.push(
            self.renderer
                .identifier(identifier_text(&name.text()))
                .to_string(),
        );
        let path = self.path.join("::");
        self.path.pop();
        let ignored = attrs
            .iter()
            .any(|meta| meta.simple_name().as_deref() == Some("ignore"));
        Some(RunnableKind::Test { path, ignored })
    }
}
