//! Follow contextual module edges from one target root.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::PathBuf,
};

use rg_cfg_eval::CfgEvaluator;
use rg_ir_model::{CrateRef, FileId, PackageSlot};
use rg_parse::ModuleFileContext;
use rg_source::{SourceError, SourceInput};
use rg_std::{ExpectedUnique, NativeOsString};
use rg_syntax::ast::{self, HasAttrs as _, HasModuleItem, HasName};
use rg_text::{Name, RustEdition};
use rg_workspace::{CargoTarget, PackageInput, PackageOrigin, TargetInput};
use wincode::{SchemaRead, SchemaWrite};

/// Only workspace files with tests need a path. Store group names once per
/// module, without retaining the source or indexing individual test functions.
#[derive(Debug, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct TestModules {
    paths: BTreeMap<FileId, ExpectedUnique<Vec<Name>>>,
    groups: BTreeSet<Vec<Name>>,
}

impl TestModules {
    /// A file imported by two different modules has no single test prefix.
    pub fn path(&self, file: FileId) -> Option<&[Name]> {
        self.paths.get(&file)?.as_option().map(Vec::as_slice)
    }

    pub fn is_group(&self, path: &[Name]) -> bool {
        self.groups.contains(path)
    }
}

/// Source membership reached through written module edges. The declaration builder extends
/// this membership when resolving module-position macros and includes.
#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub struct TargetSources {
    pub root: FileId,
    pub files: Vec<FileId>,
    /// Candidate spellings used by the module resolver, including `#[path]` and symlinks.
    pub module_paths: BTreeMap<NativeOsString, FileId>,
    pub tests: TestModules,
}

impl TargetSources {
    /// Follow source files starting at a target root or a module reached by expansion.
    pub fn discover_file(
        db: &rg_source::QueryContext<'_>,
        package_slot: PackageSlot,
        root: FileId,
        context: &ModuleFileContext,
        test_cfg: Option<CfgEvaluator<'_>>,
    ) -> ajika::Result<Self> {
        let edition = PackageInput::at(package_slot).edition(db)?;
        let mut discovery = SourceDiscovery {
            db,
            edition,
            files: BTreeSet::new(),
            module_paths: BTreeMap::new(),
            active: HashSet::new(),
            path: Vec::new(),
            tests: TestModules::default(),
        };
        discovery.visit_file(root, context, test_cfg)?;
        Ok(Self {
            root,
            files: discovery.files.into_iter().collect(),
            module_paths: discovery.module_paths,
            tests: discovery.tests,
        })
    }
}

#[ajika::query]
pub fn target_sources(
    db: &rg_source::QueryContext<'_>,
    target: CrateRef,
) -> ajika::Result<TargetSources> {
    let root_path = native_path(TargetInput::at(target).root_path(db)?)?;
    let Some(root) = SourceInput::file_at(db, &root_path)? else {
        return Err(ajika::Error::application(SourceError::Io {
            path: root_path,
            source: std::io::ErrorKind::NotFound.into(),
        }));
    };
    let context = ModuleFileContext::for_target_root(&root.path(&db.interner())?);
    // The normal module tree may omit #[cfg(test)] entirely. Check test
    // membership while following the written edges, independently of that tree.
    let package = PackageInput::at(target.package);
    let options = if package.origin(db)? == PackageOrigin::Workspace {
        Some(CargoTarget::runnable_cfg(
            package.cfg(db)?.as_ref(),
            &TargetInput::at(target).required_features(db)?,
        ))
    } else {
        None
    };
    let test_cfg = options
        .as_ref()
        .map(|options| CfgEvaluator::new(options, true));
    TargetSources::discover_file(db, target.package, root, &context, test_cfg)
}

struct SourceDiscovery<'db> {
    db: &'db rg_source::QueryContext<'db>,
    edition: RustEdition,
    files: BTreeSet<FileId>,
    module_paths: BTreeMap<NativeOsString, FileId>,
    active: HashSet<FileId>,
    path: Vec<Name>,
    tests: TestModules,
}

impl SourceDiscovery<'_> {
    fn visit_file(
        &mut self,
        file: FileId,
        context: &ModuleFileContext,
        test_cfg: Option<CfgEvaluator<'_>>,
    ) -> ajika::Result<bool> {
        // The same source can be included under multiple logical directories. Only a visit on
        // the current recursion path is a cycle regardless of its context.
        if !self.active.insert(file) {
            return Ok(false);
        }
        self.files.insert(file);
        self.db.check_cancelled()?;
        let syntax = rg_parse::source_syntax(self.db, file, self.edition)?.tree();
        let test_cfg = test_cfg.filter(|cfg| cfg.is_module_enabled(&syntax));
        let has_tests = self.visit_items(context, syntax.items(), test_cfg)?;
        if has_tests {
            self.tests
                .paths
                .entry(file)
                .or_default()
                .push(self.path.clone());
        }
        self.active.remove(&file);
        Ok(has_tests)
    }

    fn visit_items(
        &mut self,
        context: &ModuleFileContext,
        items: impl Iterator<Item = ast::Item>,
        test_cfg: Option<CfgEvaluator<'_>>,
    ) -> ajika::Result<bool> {
        let mut direct_test = false;
        let mut test_children = 0;
        for item in items {
            let module = match item {
                ast::Item::Module(module) => module,
                ast::Item::Fn(function) if !direct_test => {
                    direct_test = test_cfg.is_some_and(|cfg| {
                        cfg.active_metas(function.attrs())
                            .iter()
                            .any(rg_parse::is_test_attribute)
                            && cfg.is_syntax_enabled(&function)
                    });
                    continue;
                }
                _ => continue,
            };

            // Still visit disabled modules for ordinary source membership.
            let name = module.name();
            let child_cfg = test_cfg.filter(|cfg| name.is_some() && cfg.is_module_enabled(&module));
            if let Some(name) = &name
                && child_cfg.is_some()
            {
                self.path.push(Name::new(name.text()));
            }
            let has_tests = if let Some(items) = module.item_list() {
                let inline_context = name.map_or_else(
                    || context.clone(),
                    |name| {
                        context.descend_inline(
                            rg_text::identifier_text(&name.text()),
                            rg_parse::module_path_override(&module).as_deref(),
                        )
                    },
                );
                self.visit_items(&inline_context, items.items(), child_cfg)?
            } else if let Some(resolution) = context.resolve_module_file(&module, |path| {
                SourceInput::file_at(self.db, path).map(|resolved| resolved.is_some())
            })? {
                let (path, child_context) = resolution.into_parts();
                let child = SourceInput::file_at(self.db, &path)?
                    .expect("module path was observed as present");
                self.module_paths
                    .insert(NativeOsString::from_os_str(path.as_os_str()), child);
                self.visit_file(child, &child_context, child_cfg)?
            } else {
                false
            };
            if child_cfg.is_some() {
                self.path.pop();
            }
            if has_tests {
                test_children += 1;
            }
        }
        // A single test submodule already provides the same action.
        if direct_test || test_children > 1 {
            self.tests.groups.insert(self.path.clone());
        }
        Ok(direct_test || test_children > 0)
    }
}

fn native_path(path: NativeOsString) -> ajika::Result<PathBuf> {
    path.into_os_string()
        .map(PathBuf::from)
        .ok_or_else(|| ajika::Error::contract("invalid native source path"))
}
