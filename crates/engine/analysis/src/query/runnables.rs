//! Entry points written in a Rust file. Cargo chooses the executable, while the test
//! harness needs a name like `parser::tests::empty` relative to the crate root.

use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, FileId, Path, Span};
use rg_ir_view::{display::syntax::SyntaxRenderer, source::TestModules};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasAttrs as _, HasModuleItem, HasName as _},
};
use rg_text::Name;
use rg_workspace::CargoTarget;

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
            let sources = self.view_db().target_sources(krate)?;
            let path = sources.tests.path(file);
            let binary = target.kind.supports_cargo_run() && file == sources.root;
            if path.is_none() && !binary {
                return Ok(Vec::new());
            }

            // A binary can have a main and tests under opposite cfg(test) gates.
            let options =
                CargoTarget::runnable_cfg(&package.cfg_options, &target.required_features);
            let source = self.source_syntax(krate, file)?;
            let binary_cfg = CfgEvaluator::new(&options, false);
            let mut collector = RunnableCollector {
                renderer: SyntaxRenderer::new(package.edition),
                tests: &sources.tests,
                test_cfg: path.map(|_| CfgEvaluator::new(&options, true)),
                binary_cfg,
                path: path.unwrap_or_default().to_vec(),
                entries: Vec::new(),
            };
            collector.collect(&source, binary && binary_cfg.is_module_enabled(&source));
            // The file itself represents a module such as `tests::code_actions`.
            // At the crate root the picker already offers the whole test target.
            if !collector.path.is_empty() && collector.tests.is_group(&collector.path) {
                collector.entries.push(Runnable {
                    span: Span::from_text_range(source.syntax().text_range()),
                    selection_span: Span::full_file(0),
                    kind: RunnableKind::TestModule {
                        path: collector.test_path(),
                    },
                });
            }
            Ok(collector.entries)
        })
    }
}

struct RunnableCollector<'a> {
    tests: &'a TestModules,
    renderer: SyntaxRenderer,
    test_cfg: Option<CfgEvaluator<'a>>,
    binary_cfg: CfgEvaluator<'a>,
    path: Vec<Name>,
    entries: Vec<Runnable>,
}

impl RunnableCollector<'_> {
    /// Visit module items only. A method or a local function named `main` isn't an entry point.
    fn collect(&mut self, parent: &impl HasModuleItem, binary: bool) {
        for item in parent.items() {
            let (name, kind) = match &item {
                ast::Item::Module(module)
                    if self
                        .test_cfg
                        .is_some_and(|cfg| cfg.is_module_enabled(module)) =>
                {
                    let Some(name) = module.name() else {
                        continue;
                    };
                    self.path.push(Name::new(name.text()));
                    if let Some(items) = module.item_list() {
                        self.collect(&items, false);
                    }
                    let path = self.tests.is_group(&self.path).then(|| self.test_path());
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
        let cfg = self.test_cfg?;
        if !cfg.is_syntax_enabled(function) {
            return None;
        }

        let attrs = cfg.active_metas(function.attrs());
        if !attrs.iter().any(rg_parse::is_test_attribute) {
            return None;
        }
        self.path.push(Name::new(name.text()));
        let path = self.test_path();
        self.path.pop();
        let ignored = attrs
            .iter()
            .any(|meta| meta.simple_name().as_deref() == Some("ignore"));
        Some(RunnableKind::Test { path, ignored })
    }

    /// libtest omits the crate name. Keep raw prefixes for keywords like r#type.
    fn test_path(&self) -> String {
        self.renderer
            .path(&Path::relative(self.path.clone()))
            .to_string()
    }
}
