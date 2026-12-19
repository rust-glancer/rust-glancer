//! Follow contextual module edges from one target root.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    path::PathBuf,
};

use rg_cfg_eval::{
    CfgEvaluator, CfgExpr, CfgGate, CfgPredicate, UnsafeAttrHandling, visit_guarded_outer_metas,
};
use rg_ir_model::{CrateRef, FileId, PackageSlot};
use rg_parse::ModuleFileContext;
use rg_source::{QueryContext, SourceError, SourceInput};
use rg_std::{ExpectedUnique, NativeOsString, UniqueVec};
use rg_syntax::ast::{self, HasModuleItem, HasName};
use rg_text::Name;
use rg_workspace::{CargoTarget, PackageInput, PackageOrigin, TargetInput};
use wincode::{SchemaRead, SchemaWrite};

/// Discovery needs to know which files to lower before it can build their item trees in
/// parallel. Keep only the written modules and the conditions that can give them tests.
/// For example, renaming a test or editing its body leaves this result unchanged.
#[ajika::query(returns(ref))]
fn file_modules(
    db: &QueryContext<'_>,
    package: PackageSlot,
    file: FileId,
) -> ajika::Result<FileModules> {
    let package = PackageInput::at(package);
    let syntax = rg_parse::source_syntax(db, file, package.edition(db)?)?.tree();
    let collect_tests = package.origin(db)? == PackageOrigin::Workspace;
    Ok(FileModules {
        cfg: if collect_tests {
            CfgExpr::from_module_attrs(&syntax)
        } else {
            CfgExpr::default()
        },
        items: ModuleItems::collect(&syntax, collect_tests),
    })
}

#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct FileModules {
    cfg: CfgExpr,
    items: ModuleItems,
}

#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct ChildModule {
    name: Option<Name>,
    path_override: Option<String>,
    cfg: CfgExpr,
    inline: Option<ModuleItems>,
}

#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
struct ModuleItems {
    children: Vec<ChildModule>,
    tests: DirectTests,
}

impl ModuleItems {
    fn collect(parent: &impl HasModuleItem, collect_tests: bool) -> Self {
        let mut children = Vec::new();
        let mut tests = DirectTests::Conditional(UniqueVec::new());
        for item in parent.items() {
            match item {
                ast::Item::Module(module) => children.push(ChildModule {
                    name: module.name().map(|name| Name::new(name.text())),
                    path_override: rg_parse::module_path_override(&module),
                    cfg: if collect_tests {
                        CfgExpr::from_module_attrs(&module)
                    } else {
                        CfgExpr::default()
                    },
                    inline: module
                        .item_list()
                        .map(|items| Self::collect(&items, collect_tests)),
                }),
                ast::Item::Fn(function) if collect_tests => tests.record(&function),
                _ => {}
            }
        }
        Self { children, tests }
    }
}

/// Cargo targets that share this file can enable different features. One unconditional
/// test is enough for all of them. Otherwise keep each distinct condition once.
#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite)]
enum DirectTests {
    Always,
    Conditional(UniqueVec<CfgExpr>),
}

impl DirectTests {
    fn record(&mut self, function: &ast::Fn) {
        let Self::Conditional(tests) = self else {
            return;
        };
        let mut markers = Vec::new();
        visit_guarded_outer_metas(function, UnsafeAttrHandling::Keep, |meta, guard| {
            if rg_parse::is_test_attribute(&meta) {
                markers.push(guard.unwrap_or(CfgPredicate::True));
            }
        });
        if markers.is_empty() {
            return;
        }
        // For `#[cfg(a)] #[cfg_attr(b, test)]`, both a and b must be enabled.
        let mut cfg = CfgExpr::from_attrs(function);
        if !markers.contains(&CfgPredicate::True) {
            cfg.gates.push(CfgGate::Direct(CfgPredicate::Any(markers)));
        }
        if cfg.gates.is_empty() {
            *self = Self::Always;
        } else {
            tests.push(cfg);
        }
    }

    fn enabled(&self, cfg: CfgEvaluator<'_>) -> bool {
        match self {
            Self::Always => true,
            Self::Conditional(tests) => tests.iter().any(|test| cfg.is_enabled(test)),
        }
    }
}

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
        db: &QueryContext<'_>,
        package: PackageSlot,
        root: FileId,
        context: &ModuleFileContext,
        test_cfg: Option<CfgEvaluator<'_>>,
    ) -> ajika::Result<Self> {
        let mut discovery = SourceDiscovery {
            db,
            package,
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
pub fn target_sources(db: &QueryContext<'_>, target: CrateRef) -> ajika::Result<TargetSources> {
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
    db: &'db QueryContext<'db>,
    package: PackageSlot,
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
        let modules = file_modules(self.db, self.package, file)?;
        let test_cfg = test_cfg.filter(|cfg| cfg.is_enabled(&modules.cfg));
        let has_tests = self.visit_items(context, &modules.items, test_cfg)?;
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
        items: &ModuleItems,
        test_cfg: Option<CfgEvaluator<'_>>,
    ) -> ajika::Result<bool> {
        let direct_test = test_cfg.is_some_and(|cfg| items.tests.enabled(cfg));
        let mut test_children = 0;
        for module in &items.children {
            // Still visit disabled modules for ordinary source membership.
            let name = module.name.as_ref();
            let path_override = module.path_override.as_deref();
            let child_cfg = test_cfg.filter(|cfg| name.is_some() && cfg.is_enabled(&module.cfg));
            if let Some(name) = name
                && child_cfg.is_some()
            {
                self.path.push(name.clone());
            }
            let has_tests = if let Some(items) = &module.inline {
                let inline_context = name.map_or_else(
                    || context.clone(),
                    |name| context.descend_inline(name.as_str(), path_override),
                );
                self.visit_items(&inline_context, items, child_cfg)?
            } else if let Some(name) = name
                && let Some(resolution) =
                    context.resolve_module_name(name.as_str(), path_override, |path| {
                        SourceInput::file_at(self.db, path).map(|resolved| resolved.is_some())
                    })?
            {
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
