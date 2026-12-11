use std::fmt::Write as _;

use expect_test::Expect;
use rg_def_map::ModuleOrigin;
use rg_ir_model::{
    BindingId, BodyRef, CrateId, CrateRef, DefId, DefMapRef, EnumVariantRef, ExprId, FieldRef,
    FunctionRef, GenericParamRef, ImplRef, ItemOwner, LocalDefRef, ModuleId, ModuleRef,
    PackageSlot, PatId, SemanticItemRef, StmtId, TraitDefRef, TypeDefId, TypeDefRef,
    identity::DeclarationRef,
};
use rg_item_tree::{FieldItem, SourceLocations as _};
use rg_parse::SourceReader;
use rg_semantic_ir::{GenericParamSource, GenericsQuery};
use rg_ty::{
    AdtTy, AliasTy, ConstructorRef, FnDefRef, GenericArg, Lifetime, OpaqueTy, TraitRefLowering, Ty,
    signature::SemanticSignatureQuery,
};
use rg_workspace::{CargoTarget, Package, WorkspaceMetadata};

use crate::{
    BindingData, BodyOwner, BodySource, BodySourceItem, BodyView, ClosureCapture, ClosureKind,
    ClosureParamData, ExprBlockKind, ExprData, ExprKind, LabelData, PatBindingMode, PatData,
    PatKind, StmtKind,
    body::facts::BodyResolution,
    testonly::{BodyIrFixture, BodyIrView},
};

pub(super) fn check_project_body_ir(fixture: &str, expect: Expect) {
    let mut fixture = BodyIrFixture::build(fixture);
    fixture.inspect(|view| {
        let actual = ProjectBodyIrSnapshot::new(&view).render();
        let actual = format!("{}\n", actual.trim_end());
        expect.assert_eq(&actual);
    });
}

pub(super) fn check_project_body_ir_with_sysroot(fixture: &str, expect: Expect) {
    let mut fixture = BodyIrFixture::build_with_sysroot(fixture);
    fixture.inspect(|view| {
        let actual = ProjectBodyIrSnapshot::new(&view).render();
        let actual = format!("{}\n", actual.trim_end());
        expect.assert_eq(&actual);
    });
}

pub(super) fn check_project_body_ir_with_fake_sysroot(fixture: &str, expect: Expect) {
    let mut fixture = BodyIrFixture::build_with_fake_sysroot(fixture);
    fixture.inspect(|view| {
        let actual = ProjectBodyIrSnapshot::new(&view).render();
        let actual = format!("{}\n", actual.trim_end());
        expect.assert_eq(&actual);
    });
}

pub(super) fn check_project_body_ir_patterns(fixture: &str, expect: Expect) {
    let mut fixture = BodyIrFixture::build(fixture);
    fixture.inspect(|view| {
        let actual = ProjectBodyIrSnapshot::new(&view).render_patterns();
        let actual = format!("{}\n", actual.trim_end());
        expect.assert_eq(&actual);
    });
}

struct ProjectBodyIrSnapshot<'a> {
    project: &'a BodyIrView<'a>,
}

impl<'a> ProjectBodyIrSnapshot<'a> {
    fn new(project: &'a BodyIrView<'a>) -> Self {
        Self { project }
    }

    fn render(&self) -> String {
        Self::sorted_packages(self.project.semantic().workspace())
            .into_iter()
            .map(|(package_slot, package)| {
                let crate_dumps = Self::sorted_targets(package)
                    .into_iter()
                    .map(|(target_id, target)| {
                        CrateBodyIrSnapshot {
                            project: self.project,
                            crate_ref: CrateRef {
                                package: PackageSlot(package_slot),
                                crate_id: CrateId(target_id),
                            },
                            target_name: &target.name,
                            target_kind: target.kind.to_string(),
                        }
                        .render()
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");

                format!("package {}\n\n{crate_dumps}", package.name)
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn render_patterns(&self) -> String {
        Self::sorted_packages(self.project.semantic().workspace())
            .into_iter()
            .map(|(package_slot, package)| {
                let crate_dumps = Self::sorted_targets(package)
                    .into_iter()
                    .map(|(target_id, target)| {
                        CrateBodyIrSnapshot {
                            project: self.project,
                            crate_ref: CrateRef {
                                package: PackageSlot(package_slot),
                                crate_id: CrateId(target_id),
                            },
                            target_name: &target.name,
                            target_kind: target.kind.to_string(),
                        }
                        .render_patterns()
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");

                format!("package {}\n\n{crate_dumps}", package.name)
            })
            .collect::<Vec<_>>()
            .join("\n\n")
    }

    fn sorted_packages(workspace: &WorkspaceMetadata) -> Vec<(usize, &Package)> {
        let mut packages = workspace.packages().iter().enumerate().collect::<Vec<_>>();
        packages.sort_by(|left, right| left.1.name.cmp(&right.1.name));
        packages
    }

    fn sorted_targets(package: &Package) -> Vec<(usize, &CargoTarget)> {
        let mut targets = package.analyzed_targets().enumerate().collect::<Vec<_>>();
        targets.sort_by(|(_, left), (_, right)| {
            (
                left.kind.sort_order(),
                left.name.as_str(),
                left.src_path.as_path(),
            )
                .cmp(&(
                    right.kind.sort_order(),
                    right.name.as_str(),
                    right.src_path.as_path(),
                ))
        });
        targets
    }
}

struct CrateBodyIrSnapshot<'a> {
    project: &'a BodyIrView<'a>,
    crate_ref: CrateRef,
    target_name: &'a str,
    target_kind: String,
}

impl CrateBodyIrSnapshot<'_> {
    fn render(&self) -> String {
        let mut dump = format!("{} [{}]", self.target_name, self.target_kind);
        // Whole-project snapshots focus on workspace targets. Dependency owners remain available
        // through the fixture for tests that explicitly select them.
        if !self.project.semantic().workspace().packages()[self.crate_ref.package.0]
            .is_workspace_member
        {
            dump.push_str("\nskipped");
            return dump;
        }
        let bodies = self.project.bodies(self.crate_ref);

        // Each outer owner has an independent arena. Keep its nested bodies beside that owner.
        for (idx, (_, body)) in bodies.into_iter().enumerate() {
            if idx == 0 {
                dump.push('\n');
            } else {
                dump.push_str("\n\n");
            }
            self.render_body(body, &mut dump);
        }

        dump
    }

    fn render_patterns(&self) -> String {
        let mut dump = format!("{} [{}]", self.target_name, self.target_kind);
        // Whole-project snapshots focus on workspace targets. Dependency owners remain available
        // through the fixture for tests that explicitly select them.
        if !self.project.semantic().workspace().packages()[self.crate_ref.package.0]
            .is_workspace_member
        {
            dump.push_str("\nskipped");
            return dump;
        }
        let bodies = self.project.bodies(self.crate_ref);

        for (idx, (_, body)) in bodies.into_iter().enumerate() {
            if idx == 0 {
                dump.push('\n');
            } else {
                dump.push_str("\n\n");
            }
            self.render_body_patterns(body, &mut dump);
        }

        dump
    }

    fn render_body(&self, body: BodyView<'_>, dump: &mut String) {
        writeln!(
            dump,
            "{} @ {}",
            self.render_body_owner(body.owner()),
            self.render_source(body.source()),
        )
        .expect("string writes should not fail");

        writeln!(dump, "scopes").expect("string writes should not fail");
        for (idx, scope) in body.scopes().iter().enumerate() {
            let parent = scope
                .parent
                .map(|scope| format!("s{}", scope.0))
                .unwrap_or_else(|| "<none>".to_string());
            let bindings = if scope.bindings.is_empty() {
                "<none>".to_string()
            } else {
                scope
                    .bindings
                    .iter()
                    .map(|binding| format!("v{}", binding.0))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let source_items = if scope.source_items.is_empty() {
                String::new()
            } else {
                format!(
                    "; source_items {}",
                    scope
                        .source_items
                        .iter()
                        .map(|item| format!("i{}", item.0))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            };
            writeln!(dump, "- s{idx} parent {parent}: {bindings}{source_items}")
                .expect("string writes should not fail");
        }

        if !body.source_items().items().is_empty() {
            writeln!(dump, "source_items").expect("string writes should not fail");
            for (idx, item) in body.source_items().items().iter().enumerate() {
                self.render_source_item(body, idx, item, dump);
            }
        }

        writeln!(dump, "bindings").expect("string writes should not fail");
        for (idx, binding) in body.bindings().iter().enumerate() {
            self.render_binding(body, BindingId(idx), binding, dump);
        }

        writeln!(dump, "body").expect("string writes should not fail");
        self.render_expr(body, body.root_expr(), 0, dump);
    }

    fn render_body_patterns(&self, body: BodyView<'_>, dump: &mut String) {
        writeln!(
            dump,
            "{} @ {}",
            self.render_body_owner(body.owner()),
            self.render_source(body.source()),
        )
        .expect("string writes should not fail");

        writeln!(dump, "patterns").expect("string writes should not fail");
        if body.pats().is_empty() {
            writeln!(dump, "<none>").expect("string writes should not fail");
            return;
        }

        for (idx, pat) in body.pats().iter().enumerate() {
            self.render_pat(body, PatId(idx), pat, dump);
        }
    }

    fn render_source_item(
        &self,
        body: BodyView<'_>,
        id: usize,
        item: &BodySourceItem,
        dump: &mut String,
    ) {
        let source_item = item.item();
        let name = source_item.name.as_deref().unwrap_or("<unnamed>");
        let provenance = if body.source_at(item.source()).is_written() {
            ""
        } else {
            " generated"
        };
        writeln!(
            dump,
            "- i{} {} {}{} @ {}",
            id,
            source_item.kind.tag(),
            name,
            provenance,
            self.render_source(body.source_at(item.source())),
        )
        .expect("string writes should not fail");
    }

    fn render_binding(
        &self,
        body: BodyView<'_>,
        id: BindingId,
        binding: &BindingData,
        dump: &mut String,
    ) {
        let annotation = binding
            .annotation
            .as_ref()
            .map(|ty| format!(": {ty}"))
            .unwrap_or_default();
        let name = binding.name.as_deref().unwrap_or("<unsupported>");
        let name_span = binding
            .name_location
            .map(|id| body.span(id))
            .filter(|span| {
                *span != body.source_at(binding.source).span
                    && matches!(binding.kind, crate::BindingKind::Let)
            })
            .map(|span| {
                format!(
                    " name @ {}",
                    self.render_source(BodySource::written(
                        body.source_at(binding.source).file_id,
                        span
                    ))
                )
            })
            .unwrap_or_default();

        writeln!(
            dump,
            "- v{} {} {} `{}`{} => {} @ {}{}",
            id.0,
            binding.kind,
            name,
            self.render_source_text(body.source_at(binding.source)),
            annotation,
            self.render_ty(
                body.binding_ty(id)
                    .expect("dumped binding should have finalized facts"),
            ),
            self.render_source(body.source_at(binding.source)),
            name_span,
        )
        .expect("string writes should not fail");

        assert!(
            body.scope(binding.scope).is_some(),
            "binding scope should exist while rendering"
        );
    }

    fn render_pat(&self, body: BodyView<'_>, id: PatId, pat: &PatData, dump: &mut String) {
        writeln!(
            dump,
            "- p{} {} `{}` @ {}",
            id.0,
            self.render_pat_head(pat),
            self.render_source_text(body.source_at(pat.source)),
            self.render_source(body.source_at(pat.source)),
        )
        .expect("string writes should not fail");
    }

    fn render_pat_head(&self, pat: &PatData) -> String {
        match &pat.kind {
            PatKind::Binding {
                mode,
                binding,
                subpat,
                path,
            } => {
                let binding = binding
                    .map(|binding| format!("v{}", binding.0))
                    .unwrap_or_else(|| "<none>".to_string());
                let subpat = subpat
                    .map(|pat| format!(" subpat p{}", pat.0))
                    .unwrap_or_default();
                let path = path
                    .as_ref()
                    .map(|path| format!(" path {path}"))
                    .unwrap_or_default();
                format!(
                    "binding {} {binding}{path}{subpat}",
                    Self::render_pat_binding_mode(*mode)
                )
            }
            PatKind::Tuple { fields } => format!("tuple {}", Self::render_pat_list(fields)),
            PatKind::TupleStruct { path, fields } => {
                let path = path
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("tuple_struct {path} {}", Self::render_pat_list(fields))
            }
            PatKind::Record {
                path, fields, rest, ..
            } => {
                let path = path
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                let fields = fields
                    .iter()
                    .map(|field| {
                        let shorthand = if field.syntax.is_explicit() {
                            ""
                        } else {
                            "shorthand "
                        };
                        format!("{shorthand}{}=p{}", field.key, field.pat.0)
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                let rest = rest
                    .map(|rest| format!(" rest p{}", rest.0))
                    .unwrap_or_default();
                format!("record {path} [{fields}]{rest}")
            }
            PatKind::Or { pats } => format!("or {}", Self::render_pat_list(pats)),
            PatKind::Slice { fields } => format!("slice {}", Self::render_pat_list(fields)),
            PatKind::Ref { mutability, pat } => format!("ref {mutability} p{}", pat.0),
            PatKind::Box { pat } => format!("box p{}", pat.0),
            PatKind::Path { path } => {
                let path = path
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("path {path}")
            }
            PatKind::Rest => "rest".to_string(),
            PatKind::Literal { kind, negated } => {
                let prefix = if *negated { "-" } else { "" };
                format!("literal {prefix}{kind}")
            }
            PatKind::Range { start, end, kind } => {
                let start = start
                    .map(|pat| format!("p{}", pat.0))
                    .unwrap_or_else(|| "<open>".to_string());
                let end = end
                    .map(|pat| format!("p{}", pat.0))
                    .unwrap_or_else(|| "<open>".to_string());
                let kind = kind
                    .map(|kind| kind.to_string())
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("range {start} {kind} {end}")
            }
            PatKind::ConstBlock { expr } => {
                let expr = expr
                    .map(|expr| format!("e{}", expr.0))
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("const_block {expr}")
            }
            PatKind::Wildcard => "wildcard".to_string(),
            PatKind::Unsupported => "unsupported".to_string(),
        }
    }

    fn render_statement(
        &self,
        body: BodyView<'_>,
        statement: StmtId,
        depth: usize,
        dump: &mut String,
    ) {
        let data = body
            .statement(statement)
            .expect("statement id should exist while rendering body IR");

        match &data.kind {
            StmtKind::Let {
                scope: _,
                pat: _,
                bindings,
                annotation,
                initializer,
                else_branch,
            } => {
                let bindings = bindings
                    .iter()
                    .map(|binding| format!("v{}", binding.0))
                    .collect::<Vec<_>>()
                    .join(", ");
                let annotation = annotation
                    .as_ref()
                    .map(|ty| format!(": {ty}"))
                    .unwrap_or_default();
                writeln!(
                    dump,
                    "{}stmt s{} let {bindings}{annotation} @ {}",
                    Self::indent(depth),
                    statement.0,
                    self.render_source(body.source_at(data.source)),
                )
                .expect("string writes should not fail");
                if let Some(initializer) = initializer {
                    writeln!(dump, "{}initializer", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *initializer, depth + 2, dump);
                }
                if let Some(else_branch) = else_branch {
                    writeln!(dump, "{}else", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *else_branch, depth + 2, dump);
                }
            }
            StmtKind::Expr {
                expr,
                has_semicolon,
            } => {
                let suffix = if *has_semicolon { ";" } else { "" };
                writeln!(
                    dump,
                    "{}stmt s{} expr{suffix} @ {}",
                    Self::indent(depth),
                    statement.0,
                    self.render_source(body.source_at(data.source)),
                )
                .expect("string writes should not fail");
                self.render_expr(body, *expr, depth + 1, dump);
            }
            StmtKind::Item { item } => {
                writeln!(
                    dump,
                    "{}stmt s{} source_item i{} @ {}",
                    Self::indent(depth),
                    statement.0,
                    item.0,
                    self.render_source(body.source_at(data.source)),
                )
                .expect("string writes should not fail");
            }
            StmtKind::ItemIgnored => {
                writeln!(
                    dump,
                    "{}stmt s{} item <ignored> @ {}",
                    Self::indent(depth),
                    statement.0,
                    self.render_source(body.source_at(data.source)),
                )
                .expect("string writes should not fail");
            }
        }
    }

    fn render_expr(&self, body: BodyView<'_>, expr: ExprId, depth: usize, dump: &mut String) {
        let data = body
            .expr(expr)
            .expect("expr id should exist while rendering body IR");
        let resolution = body
            .expr_resolution(expr)
            .expect("expr resolution should exist while rendering body IR");
        let ty = body
            .expr_ty(expr)
            .expect("expr type should exist while rendering body IR");
        writeln!(
            dump,
            "{}expr e{} {}{} => {} @ {}",
            Self::indent(depth),
            expr.0,
            self.render_expr_head(body, data),
            self.render_resolution(resolution),
            self.render_ty(ty),
            self.render_source(body.source_at(data.source)),
        )
        .expect("string writes should not fail");

        match &data.kind {
            ExprKind::Block {
                statements, tail, ..
            } => {
                for statement in statements {
                    self.render_statement(body, *statement, depth + 1, dump);
                }
                if let Some(tail) = tail {
                    writeln!(dump, "{}tail", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *tail, depth + 2, dump);
                }
            }
            ExprKind::Call { callee, args } => {
                if let Some(callee) = callee {
                    writeln!(dump, "{}callee", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *callee, depth + 2, dump);
                }
                for arg in args {
                    writeln!(dump, "{}arg", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *arg, depth + 2, dump);
                }
            }
            ExprKind::Tuple { fields } => {
                for field in fields {
                    writeln!(dump, "{}field", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *field, depth + 2, dump);
                }
            }
            ExprKind::Array { elements } => {
                for element in elements {
                    writeln!(dump, "{}element", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *element, depth + 2, dump);
                }
            }
            ExprKind::RepeatArray {
                initializer,
                repeat,
                ..
            } => {
                if let Some(initializer) = initializer {
                    writeln!(dump, "{}initializer", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *initializer, depth + 2, dump);
                }
                if let Some(repeat) = repeat {
                    writeln!(dump, "{}repeat", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *repeat, depth + 2, dump);
                }
            }
            ExprKind::Index { base, index } => {
                if let Some(base) = base {
                    writeln!(dump, "{}base", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *base, depth + 2, dump);
                }
                if let Some(index) = index {
                    writeln!(dump, "{}index", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *index, depth + 2, dump);
                }
            }
            ExprKind::Range { start, end, .. } => {
                if let Some(start) = start {
                    writeln!(dump, "{}start", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *start, depth + 2, dump);
                }
                if let Some(end) = end {
                    writeln!(dump, "{}end", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *end, depth + 2, dump);
                }
            }
            ExprKind::Cast { expr: inner, .. } | ExprKind::Unary { expr: inner, .. } => {
                if let Some(inner) = inner {
                    writeln!(dump, "{}inner", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *inner, depth + 2, dump);
                }
            }
            ExprKind::Binary { lhs, rhs, .. } => {
                if let Some(lhs) = lhs {
                    writeln!(dump, "{}lhs", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *lhs, depth + 2, dump);
                }
                if let Some(rhs) = rhs {
                    writeln!(dump, "{}rhs", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *rhs, depth + 2, dump);
                }
            }
            ExprKind::Assign { target, value, .. } => {
                if let Some(target) = target {
                    writeln!(dump, "{}target", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *target, depth + 2, dump);
                }
                if let Some(value) = value {
                    writeln!(dump, "{}value", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *value, depth + 2, dump);
                }
            }
            ExprKind::Match { scrutinee, arms } => {
                if let Some(scrutinee) = scrutinee {
                    writeln!(dump, "{}scrutinee", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *scrutinee, depth + 2, dump);
                }
                for arm in arms {
                    writeln!(dump, "{}arm s{}", Self::indent(depth + 1), arm.scope.0)
                        .expect("string writes should not fail");
                    if let Some(guard) = arm.guard {
                        writeln!(dump, "{}guard", Self::indent(depth + 2))
                            .expect("string writes should not fail");
                        self.render_expr(body, guard, depth + 3, dump);
                    }
                    if let Some(expr) = arm.expr {
                        self.render_expr(body, expr, depth + 2, dump);
                    }
                }
            }
            ExprKind::If {
                condition,
                then_branch,
                else_branch,
            } => {
                if let Some(condition) = condition {
                    writeln!(dump, "{}condition", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *condition, depth + 2, dump);
                }
                if let Some(then_branch) = then_branch {
                    writeln!(dump, "{}then", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *then_branch, depth + 2, dump);
                }
                if let Some(else_branch) = else_branch {
                    writeln!(dump, "{}else", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *else_branch, depth + 2, dump);
                }
            }
            ExprKind::Let { initializer, .. } => {
                if let Some(initializer) = initializer {
                    writeln!(dump, "{}initializer", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *initializer, depth + 2, dump);
                }
            }
            ExprKind::Closure {
                body: closure_body, ..
            } => {
                if let Some(closure_body) = closure_body {
                    writeln!(dump, "{}body", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *closure_body, depth + 2, dump);
                }
            }
            ExprKind::Loop {
                body: loop_body, ..
            } => {
                if let Some(loop_body) = loop_body {
                    writeln!(dump, "{}body", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *loop_body, depth + 2, dump);
                }
            }
            ExprKind::While {
                condition,
                body: loop_body,
                ..
            } => {
                if let Some(condition) = condition {
                    writeln!(dump, "{}condition", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *condition, depth + 2, dump);
                }
                if let Some(loop_body) = loop_body {
                    writeln!(dump, "{}body", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *loop_body, depth + 2, dump);
                }
            }
            ExprKind::For {
                iterable,
                body: loop_body,
                ..
            } => {
                if let Some(iterable) = iterable {
                    writeln!(dump, "{}iterable", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *iterable, depth + 2, dump);
                }
                if let Some(loop_body) = loop_body {
                    writeln!(dump, "{}body", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *loop_body, depth + 2, dump);
                }
            }
            ExprKind::Break { value, .. } => {
                if let Some(value) = value {
                    writeln!(dump, "{}value", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *value, depth + 2, dump);
                }
            }
            ExprKind::MethodCall { receiver, args, .. } => {
                if let Some(receiver) = receiver {
                    writeln!(dump, "{}receiver", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *receiver, depth + 2, dump);
                }
                for arg in args {
                    writeln!(dump, "{}arg", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *arg, depth + 2, dump);
                }
            }
            ExprKind::Field { base, .. } => {
                if let Some(base) = base {
                    writeln!(dump, "{}base", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *base, depth + 2, dump);
                }
            }
            ExprKind::Record { fields, spread, .. } => {
                for field in fields {
                    if let Some(value) = field.value {
                        writeln!(dump, "{}field {}", Self::indent(depth + 1), field.key)
                            .expect("string writes should not fail");
                        self.render_expr(body, value, depth + 2, dump);
                    }
                }
                if let Some(spread) = spread {
                    writeln!(
                        dump,
                        "{}spread @ {}",
                        Self::indent(depth + 1),
                        self.render_source(BodySource::written(
                            body.source_at(data.source).file_id,
                            body.span(spread.location)
                        ))
                    )
                    .expect("string writes should not fail");
                    if let Some(expr) = spread.expr {
                        self.render_expr(body, expr, depth + 2, dump);
                    }
                }
            }
            ExprKind::Wrapper { inner, .. } => {
                if let Some(inner) = inner {
                    writeln!(dump, "{}inner", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *inner, depth + 2, dump);
                }
            }
            ExprKind::BuiltinMacro { args, .. } => {
                for arg in args {
                    writeln!(dump, "{}arg", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *arg, depth + 2, dump);
                }
            }
            ExprKind::Yield { value } | ExprKind::Yeet { value } | ExprKind::Become { value } => {
                if let Some(value) = value {
                    writeln!(dump, "{}value", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *value, depth + 2, dump);
                }
            }
            ExprKind::Unknown { children, .. } => {
                for child in children {
                    writeln!(dump, "{}child", Self::indent(depth + 1))
                        .expect("string writes should not fail");
                    self.render_expr(body, *child, depth + 2, dump);
                }
            }
            ExprKind::Path { .. } | ExprKind::Literal { .. } | ExprKind::Opaque { .. } => {}
            ExprKind::Continue { .. } | ExprKind::Underscore => {}
        }
    }

    fn render_expr_head(&self, body: BodyView<'_>, data: &ExprData) -> String {
        match &data.kind {
            ExprKind::Block {
                kind, label, scope, ..
            } => {
                let modifier = match kind {
                    ExprBlockKind::Plain => String::new(),
                    kind => format!(" {kind}"),
                };
                format!(
                    "block{}{} s{}",
                    Self::render_label_suffix(label.as_ref()),
                    modifier,
                    scope.0
                )
            }
            ExprKind::Path { path } => format!("path {path}"),
            ExprKind::Call { .. } => "call".to_string(),
            ExprKind::Tuple { .. } => "tuple".to_string(),
            ExprKind::Array { .. } => "array".to_string(),
            ExprKind::RepeatArray { .. } => "repeat_array".to_string(),
            ExprKind::Index { .. } => "index".to_string(),
            ExprKind::Range { kind, .. } => {
                let kind = kind
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("range {kind}")
            }
            ExprKind::Cast { ty, .. } => {
                let ty = ty
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("cast as {ty}")
            }
            ExprKind::Opaque { ty } => format!("opaque {ty}"),
            ExprKind::Unary { op, .. } => {
                let op = op
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("unary {op}")
            }
            ExprKind::Binary { op, .. } => {
                let op = op
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("binary {op}")
            }
            ExprKind::Assign { op, .. } => {
                let op = op
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("assign {op}")
            }
            ExprKind::Match { .. } => "match".to_string(),
            ExprKind::If { .. } => "if".to_string(),
            ExprKind::Let {
                scope, bindings, ..
            } => {
                format!("let s{} {}", scope.0, Self::render_binding_list(bindings))
            }
            ExprKind::Closure {
                scope,
                capture,
                kind,
                params,
                ret_ty,
                ..
            } => {
                let capture = match capture {
                    ClosureCapture::Inferred => "",
                    ClosureCapture::Move => " move",
                };
                let kind = match kind {
                    ClosureKind::Normal => "",
                    ClosureKind::Async => " async",
                };
                let params = params
                    .iter()
                    .map(Self::render_closure_param)
                    .collect::<Vec<_>>()
                    .join(", ");
                let ret_ty = ret_ty
                    .as_ref()
                    .map(|ty| format!(" -> {ty}"))
                    .unwrap_or_default();
                format!("closure{kind}{capture} s{} ({params}){ret_ty}", scope.0)
            }
            ExprKind::Loop { label, .. } => {
                format!("loop{}", Self::render_label_suffix(label.as_ref()))
            }
            ExprKind::While { label, .. } => {
                format!("while{}", Self::render_label_suffix(label.as_ref()))
            }
            ExprKind::For {
                label,
                scope,
                bindings,
                ..
            } => {
                format!(
                    "for{} s{} {}",
                    Self::render_label_suffix(label.as_ref()),
                    scope.0,
                    Self::render_binding_list(bindings)
                )
            }
            ExprKind::Break { label, .. } => {
                format!("break{}", Self::render_label_suffix(label.as_ref()))
            }
            ExprKind::Continue { label } => {
                format!("continue{}", Self::render_label_suffix(label.as_ref()))
            }
            ExprKind::MethodCall {
                method_name,
                generic_args,
                ..
            } => {
                let generic_args = Self::render_item_generic_args(generic_args);
                format!("method_call {method_name}{generic_args}")
            }
            ExprKind::Field { field, .. } => {
                let field = field
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("field {field}")
            }
            ExprKind::Record { path, .. } => {
                let path = path
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "<missing>".to_string());
                format!("record {path}")
            }
            ExprKind::Wrapper { kind, .. } => format!("wrapper {kind}"),
            ExprKind::BuiltinMacro { kind, .. } => format!("builtin_macro {kind}"),
            ExprKind::Literal { kind } => {
                format!(
                    "literal {kind} `{}`",
                    self.render_source_text(body.source_at(data.source))
                )
            }
            ExprKind::Underscore => "underscore".to_string(),
            ExprKind::Yield { .. } => "yield".to_string(),
            ExprKind::Yeet { .. } => "yeet".to_string(),
            ExprKind::Become { .. } => "become".to_string(),
            ExprKind::Unknown { .. } => {
                format!(
                    "unknown `{}`",
                    self.render_source_text(body.source_at(data.source))
                )
            }
        }
    }

    fn render_resolution(&self, resolution: &BodyResolution) -> String {
        match resolution {
            BodyResolution::Binding(binding) => format!(" -> local v{}", binding.0),
            BodyResolution::Declarations(declarations) if declarations.is_empty() => {
                " -> item <unresolved>".to_string()
            }
            BodyResolution::Declarations(declarations) => {
                let mut declarations = declarations
                    .iter()
                    .map(|declaration| self.render_resolved_declaration_ref(*declaration))
                    .collect::<Vec<_>>();
                declarations.sort();
                format!(" -> {}", declarations.join(" | "))
            }
            BodyResolution::Unknown => String::new(),
        }
    }

    fn render_ty(&self, ty: &Ty) -> String {
        match ty {
            Ty::Unit => "()".to_string(),
            Ty::Never => "!".to_string(),
            Ty::Primitive(primitive) => primitive.label().to_string(),
            Ty::Tuple(fields) => {
                let fields = fields
                    .iter()
                    .map(|ty| self.render_ty(ty))
                    .collect::<Vec<_>>();
                let suffix = if fields.len() == 1 { "," } else { "" };
                format!("({}{suffix})", fields.join(", "))
            }
            Ty::Array { inner, len } => format!("[{}; {}]", self.render_ty(inner), len),
            Ty::Slice(inner) => format!("[{}]", self.render_ty(inner)),
            Ty::Reference {
                lifetime,
                mutability,
                inner,
            } => {
                let lifetime = match lifetime {
                    Lifetime::Erased => String::new(),
                    lifetime => format!("{lifetime} "),
                };
                format!(
                    "&{lifetime}{}{}",
                    if matches!(mutability, rg_ir_model::Mutability::Mutable) {
                        "mut "
                    } else {
                        ""
                    },
                    self.render_ty(inner)
                )
            }
            Ty::RawPointer { mutability, inner } => {
                let qualifier = if matches!(mutability, rg_ir_model::Mutability::Mutable) {
                    "mut"
                } else {
                    "const"
                };
                format!("*{qualifier} {}", self.render_ty(inner))
            }
            Ty::FnPointer { params, ret } => {
                let params = params
                    .iter()
                    .map(|param| self.render_ty(param))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("fn({params}) -> {}", self.render_ty(ret))
            }
            Ty::Param(param) => self.render_type_param(*param),
            Ty::Alias(AliasTy::Opaque(opaque)) => self.render_opaque(opaque),
            Ty::Alias(AliasTy::Projection(alias)) => format!(
                "projection {}{}",
                self.render_semantic_item_ref(SemanticItemRef::TypeAlias(alias.associated_ty)),
                self.render_generic_args(&alias.args)
            ),
            Ty::Closure(closure) => format!("closure #{}", closure.id),
            Ty::AsyncCoroutine(coroutine) => {
                format!(
                    "impl Future<Output = {}>",
                    self.render_ty(&coroutine.output)
                )
            }
            Ty::FnDef(item) => {
                let def = match item.def {
                    FnDefRef::Function(function) => self.render_function_ref(function),
                    FnDefRef::Constructor(ConstructorRef::Struct(def)) => {
                        self.render_type_def_ref(def)
                    }
                    FnDefRef::Constructor(ConstructorRef::Variant(variant)) => {
                        self.render_enum_variant_ref(variant)
                    }
                };
                format!(
                    "function item {}{}",
                    def,
                    self.render_generic_args(&item.args)
                )
            }
            Ty::Adt(ty) => format!("nominal {}", self.render_body_nominal_ty(ty)),
            Ty::Dyn(object) => {
                let mut args = object
                    .args
                    .iter()
                    .map(|arg| self.render_generic_arg(arg))
                    .collect::<Vec<_>>();
                for binding in &object.associated_types {
                    let name = self
                        .project
                        .item_query()
                        .type_alias_data(binding.associated_ty)
                        .expect("fixture alias should load")
                        .map(|data| data.name.to_string())
                        .unwrap_or_else(|| "<missing>".to_string());
                    args.push(format!("{name} = {}", self.render_ty(&binding.ty)));
                }
                let args = if args.is_empty() {
                    String::new()
                } else {
                    format!("<{}>", args.join(", "))
                };
                let lifetime = match object.lifetime {
                    Lifetime::Erased => String::new(),
                    lifetime => format!(" + {lifetime}"),
                };
                let auto_traits = object
                    .auto_traits
                    .iter()
                    .map(|def| format!(" + {}", self.render_trait_ref(*def)))
                    .collect::<String>();
                format!(
                    "dyn {}{args}{auto_traits}{lifetime}",
                    self.render_trait_ref(object.def)
                )
            }
            Ty::Unknown => "<unknown>".to_string(),
        }
    }

    fn render_type_param(&self, param: rg_ir_model::TypeParamRef) -> String {
        let generics = GenericsQuery::new(self.project)
            .generics(param.owner)
            .expect("fixture generic declarations should be available while rendering a type");
        let Some(data) = generics
            .iter()
            .find(|data| data.param() == GenericParamRef::Type(param))
        else {
            return "param <missing>".to_string();
        };
        match data.source() {
            GenericParamSource::Type(source) => format!("param {}", source.name),
            GenericParamSource::TraitSelf => "param Self".to_string(),
            GenericParamSource::ArgumentImplTrait(_) => {
                let bounds = SemanticSignatureQuery::new(self.project, self.project)
                    .function_type_param_bounds(param)
                    .expect("fixture APIT predicates should lower while rendering a type")
                    .iter()
                    .map(|bound| self.render_opaque_bound(bound))
                    .collect::<Vec<_>>();
                if bounds.is_empty() {
                    "param <argument impl Trait>".to_string()
                } else {
                    format!("impl {}", bounds.join(" + "))
                }
            }
            GenericParamSource::Lifetime(_) | GenericParamSource::Const(_) => {
                unreachable!("a type parameter should have type-like provenance")
            }
        }
    }

    fn render_opaque(&self, opaque: &OpaqueTy) -> String {
        let mut bounds = SemanticSignatureQuery::new(self.project, self.project)
            .opaque_bounds(opaque)
            .expect("fixture opaque predicates should lower while rendering a type")
            .unwrap_or_default()
            .iter()
            .map(|bound| self.render_opaque_bound(bound))
            .collect::<Vec<_>>();
        bounds.sort();
        if bounds.is_empty() {
            "impl _".to_string()
        } else {
            format!("impl {}", bounds.join(" + "))
        }
    }

    fn render_opaque_bound(&self, bound: &TraitRefLowering) -> String {
        let mut args = bound
            .application
            .args
            .iter()
            .skip(1)
            .map(|arg| self.render_generic_arg(arg))
            .collect::<Vec<_>>();
        for binding in &bound.associated_types {
            let name = self
                .project
                .item_query()
                .type_alias_data(binding.projection.associated_ty)
                .expect("fixture alias should load")
                .map(|data| data.name.to_string())
                .unwrap_or_else(|| "<missing>".to_string());
            args.push(format!("{name} = {}", self.render_ty(&binding.ty)));
        }
        let args = if args.is_empty() {
            String::new()
        } else {
            format!("<{}>", args.join(", "))
        };
        format!("{}{args}", self.render_trait_ref(bound.application.def))
    }

    fn render_body_nominal_ty(&self, ty: &AdtTy) -> String {
        format!(
            "{}{}",
            self.render_type_def_ref(ty.def),
            self.render_generic_args(&ty.args)
        )
    }

    fn render_generic_args(&self, args: &[GenericArg]) -> String {
        if args.is_empty() {
            return String::new();
        }

        format!(
            "<{}>",
            args.iter()
                .map(|arg| self.render_generic_arg(arg))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    fn render_generic_arg(&self, arg: &GenericArg) -> String {
        match arg {
            GenericArg::Type(ty) => self.render_ty(ty),
            GenericArg::Lifetime(lifetime) => lifetime.to_string(),
            GenericArg::Const(value) => value.to_string(),
        }
    }

    fn render_def(&self, def: DefId) -> String {
        match def {
            DefId::Module(module_ref) => format!("module {}", self.render_module_ref(module_ref)),
            DefId::Local(local_def) => self.render_local_def(local_def),
            DefId::EnumVariant(variant_def) => {
                let variant_data = match variant_def.origin {
                    DefMapRef::Crate(target) => self.project.def_map(target).and_then(|def_map| {
                        def_map
                            .local_enum_variant(variant_def.local_enum_variant)
                            .expect("fixture variant read")
                    }),
                    DefMapRef::Body(body) => self.project.body_def_map(body).and_then(|def_map| {
                        def_map.local_enum_variant(variant_def.local_enum_variant)
                    }),
                };
                if let Some(variant_data) = variant_data
                    && let Some(SemanticItemRef::TypeDef(TypeDefRef {
                        id: TypeDefId::Enum(enum_id),
                        ..
                    })) = self
                        .project
                        .item_query()
                        .semantic_item_for_local_def(LocalDefRef {
                            origin: variant_def.origin,
                            local_def: variant_data.enum_def,
                        })
                        .expect("fixture definition should load")
                {
                    self.render_enum_variant_ref(EnumVariantRef {
                        origin: variant_def.origin,
                        enum_id,
                        index: variant_data.index,
                    })
                } else {
                    "variant <unresolved>".to_string()
                }
            }
        }
    }

    fn render_resolved_declaration_ref(&self, declaration: DeclarationRef) -> String {
        match declaration {
            DeclarationRef::Module(module) => {
                format!("item {}", self.render_def(DefId::Module(module)))
            }
            DeclarationRef::LocalDef(local_def) => {
                format!("item {}", self.render_def(DefId::Local(local_def)))
            }
            DeclarationRef::Item(item) => self.render_semantic_item_ref(item),
            DeclarationRef::Field(field) => self.render_field_ref(field),
            DeclarationRef::EnumVariant(variant) => self.render_enum_variant_ref(variant),
            DeclarationRef::BodyBinding(_) => "local <binding>".to_string(),
        }
    }

    fn render_body_owner(&self, owner: BodyOwner) -> String {
        self.render_resolved_declaration_ref(owner.declaration())
    }

    fn render_semantic_item_ref(&self, item: SemanticItemRef) -> String {
        match item {
            SemanticItemRef::TypeDef(ty) => self.render_type_def_ref(ty),
            SemanticItemRef::Trait(trait_ref) => self.render_trait_ref(trait_ref),
            SemanticItemRef::Impl(impl_ref) => self.render_impl_ref(impl_ref),
            SemanticItemRef::Function(function) => self.render_function_ref(function),
            SemanticItemRef::TypeAlias(type_alias_ref) => {
                let data = self
                    .project
                    .item_query()
                    .type_alias_data(type_alias_ref)
                    .expect("fixture item should load")
                    .expect("type alias ref should exist while rendering body IR");
                format!(
                    "type {}::{}",
                    self.render_owner(data.owner, type_alias_ref.store.origin),
                    data.name
                )
            }
            SemanticItemRef::Const(const_ref) => {
                let data = self
                    .project
                    .item_query()
                    .const_data(const_ref)
                    .expect("fixture item should load")
                    .expect("const ref should exist while rendering body IR");
                format!(
                    "const {}::{}",
                    self.render_owner(data.owner, const_ref.store.origin),
                    data.name
                )
            }
            SemanticItemRef::Static(static_ref) => {
                let data = self
                    .project
                    .item_query()
                    .static_data(static_ref)
                    .expect("fixture item should load")
                    .expect("static ref should exist while rendering body IR");
                format!(
                    "static {}::{}",
                    self.render_module_ref(data.owner),
                    data.name
                )
            }
        }
    }

    fn render_local_def(&self, local_def: LocalDefRef) -> String {
        let Some(item) = self
            .project
            .item_query()
            .semantic_item_for_local_def(local_def)
            .expect("fixture definition should load")
        else {
            return "<unsupported>".to_string();
        };
        let items = self
            .project
            .item_query()
            .semantic_item_view(item)
            .expect("fixture item should load")
            .expect("fixture item exists");

        match item {
            SemanticItemRef::Impl(impl_ref) => self.render_impl_ref(impl_ref),
            SemanticItemRef::TypeDef(TypeDefRef {
                id: TypeDefId::Struct(_),
                ..
            }) => {
                let data = items
                    .struct_data()
                    .expect("struct id should exist while rendering body IR");
                format!(
                    "struct {}::{}",
                    self.render_module_ref(data.owner),
                    data.name
                )
            }
            SemanticItemRef::TypeDef(TypeDefRef {
                id: TypeDefId::Union(_),
                ..
            }) => {
                let data = items
                    .union_data()
                    .expect("union id should exist while rendering body IR");
                format!(
                    "union {}::{}",
                    self.render_module_ref(data.owner),
                    data.name
                )
            }
            SemanticItemRef::TypeDef(TypeDefRef {
                id: TypeDefId::Enum(_),
                ..
            }) => {
                let data = items
                    .enum_data()
                    .expect("enum id should exist while rendering body IR");
                format!("enum {}::{}", self.render_module_ref(data.owner), data.name)
            }
            SemanticItemRef::Trait(_) => {
                let data = items
                    .trait_data()
                    .expect("trait id should exist while rendering body IR");
                format!(
                    "trait {}::{}",
                    self.render_module_ref(data.owner),
                    data.name
                )
            }
            SemanticItemRef::Function(function) => self.render_function_ref(function),
            SemanticItemRef::TypeAlias(_) => {
                let data = items
                    .type_alias_data()
                    .expect("type alias id should exist while rendering body IR");
                format!(
                    "type {}::{}",
                    self.render_owner(data.owner, local_def.origin),
                    data.name
                )
            }
            SemanticItemRef::Const(_) => {
                let data = items
                    .const_data()
                    .expect("const id should exist while rendering body IR");
                format!(
                    "const {}::{}",
                    self.render_owner(data.owner, local_def.origin),
                    data.name
                )
            }
            SemanticItemRef::Static(_) => {
                let data = items
                    .static_data()
                    .expect("static id should exist while rendering body IR");
                format!(
                    "static {}::{}",
                    self.render_module_ref(data.owner),
                    data.name
                )
            }
        }
    }

    fn render_type_def_ref(&self, ty: TypeDefRef) -> String {
        let items = self
            .project
            .item_query()
            .semantic_item_view(ty.into())
            .expect("fixture type should load")
            .expect("fixture type exists");

        match ty.id {
            TypeDefId::Struct(_) => {
                let data = items
                    .struct_data()
                    .expect("struct id should exist while rendering body type");
                format!(
                    "struct {}::{}{}",
                    self.render_module_ref(data.owner),
                    data.name,
                    self.render_local_def_source_suffix(data.local_def),
                )
            }
            TypeDefId::Enum(_) => {
                let data = items
                    .enum_data()
                    .expect("enum id should exist while rendering body type");
                format!(
                    "enum {}::{}{}",
                    self.render_module_ref(data.owner),
                    data.name,
                    self.render_local_def_source_suffix(data.local_def),
                )
            }
            TypeDefId::Union(_) => {
                let data = items
                    .union_data()
                    .expect("union id should exist while rendering body type");
                format!(
                    "union {}::{}{}",
                    self.render_module_ref(data.owner),
                    data.name,
                    self.render_local_def_source_suffix(data.local_def),
                )
            }
        }
    }

    fn render_local_def_source_suffix(&self, local_def: LocalDefRef) -> String {
        let DefMapRef::Body(body_ref) = local_def.origin else {
            return String::new();
        };
        let Some(def_map) = self.project.body_def_map(body_ref) else {
            return String::new();
        };
        let Some(data) = def_map.local_def(local_def.local_def) else {
            return String::new();
        };

        format!(
            " @ {}",
            self.render_source(BodySource::written(
                data.file_id,
                self.project
                    .body(body_ref)
                    .expect("fixture body")
                    .sources()
                    .location(data.location)
                    .expect("fixture declaration location")
                    .span
            ))
        )
    }

    fn render_field_ref(&self, field_ref: FieldRef) -> String {
        let field = self
            .field_data(field_ref)
            .expect("field ref should exist while rendering body IR");
        let name = field
            .key_declaration_label()
            .unwrap_or_else(|| "<missing>".to_string());

        format!(
            "field {}::{name}",
            self.render_type_def_ref(field_ref.owner)
        )
    }

    fn field_data(&self, field_ref: FieldRef) -> Option<&FieldItem> {
        self.project
            .item_query()
            .field_data(field_ref)
            .expect("fixture field should load")
            .map(|data| data.field)
    }

    fn render_enum_variant_ref(&self, variant_ref: EnumVariantRef) -> String {
        let data = self
            .project
            .item_query()
            .enum_variant_data(variant_ref)
            .expect("fixture variant should load")
            .expect("fixture variant exists");
        let variant = data.variant;

        format!(
            "variant {}::{}",
            self.render_type_def_ref(TypeDefRef {
                origin: variant_ref.origin,
                id: TypeDefId::Enum(variant_ref.enum_id),
            }),
            variant.name
        )
    }

    fn render_function_ref(&self, function_ref: FunctionRef) -> String {
        let data = self
            .project
            .item_query()
            .function_data(function_ref)
            .expect("fixture item should load")
            .expect("function id should exist while rendering body IR");
        let owner = self.render_owner(data.owner, function_ref.store.origin);

        format!("fn {owner}::{}", data.name)
    }

    fn render_owner(&self, owner: ItemOwner, origin: DefMapRef) -> String {
        match owner {
            ItemOwner::Module(module_ref) => self.render_module_ref(module_ref),
            ItemOwner::Trait(trait_id) => self.render_trait_ref(TraitDefRef {
                origin,
                id: trait_id,
            }),
            ItemOwner::Impl(impl_id) => self.render_impl_ref(ImplRef {
                origin,
                id: impl_id,
            }),
        }
    }

    fn render_trait_ref(&self, trait_ref: TraitDefRef) -> String {
        let data = self
            .project
            .item_query()
            .trait_data(trait_ref)
            .expect("fixture item should load")
            .expect("trait id should exist while rendering body IR");

        format!(
            "trait {}::{}",
            self.render_module_ref(data.owner),
            data.name
        )
    }

    fn render_impl_ref(&self, impl_ref: ImplRef) -> String {
        let data = self
            .project
            .item_query()
            .impl_data(impl_ref)
            .expect("fixture item should load")
            .expect("impl id should exist while rendering body IR");

        match &data.trait_ref {
            Some(trait_ref) => format!("impl {trait_ref} for {}", data.self_ty),
            None => format!("impl {}", data.self_ty),
        }
    }

    fn render_module_ref(&self, module_ref: ModuleRef) -> String {
        let crate_ref = match module_ref.origin {
            DefMapRef::Crate(crate_ref) => crate_ref,
            DefMapRef::Body(body_ref) => {
                return self.render_body_module_ref(body_ref, module_ref.module);
            }
        };
        let package = self
            .project
            .semantic()
            .workspace()
            .packages()
            .get(crate_ref.package.0)
            .expect("package slot should exist while rendering body IR module");
        let target = self
            .project
            .semantic()
            .workspace()
            .target(crate_ref)
            .expect("fixture target should exist");

        format!(
            "{}[{}]::{}",
            package.name,
            target.kind,
            self.module_path(module_ref),
        )
    }

    fn render_body_module_ref(&self, body_ref: BodyRef, module: ModuleId) -> String {
        let Some(body) = self.project.body(body_ref) else {
            return "<missing>".to_string();
        };
        let Some(def_map) = self.project.body_def_map(body_ref) else {
            return self.render_body_owner(body.owner());
        };
        let Some(module_data) = def_map.module(module) else {
            return "<missing>".to_string();
        };

        if matches!(module_data.origin, ModuleOrigin::Synthetic { .. }) {
            return self.render_body_owner(body.owner());
        }

        let parent_path = module_data
            .parent
            .map(|parent| self.render_body_module_ref(body_ref, parent))
            .unwrap_or_else(|| self.render_body_owner(body.owner()));
        let Some(name) = module_data.name.as_deref() else {
            return parent_path;
        };
        format!("{parent_path}::{name}")
    }

    fn module_path(&self, module_ref: ModuleRef) -> String {
        let module = self
            .project
            .def_map(module_ref.origin.origin_crate())
            .expect("crate def map should exist while rendering body IR module path")
            .module(module_ref.module)
            .expect("fixture module read")
            .expect("module id should exist while rendering body IR module path");

        match module.parent {
            Some(parent) => {
                let parent_path = self.module_path(ModuleRef {
                    origin: module_ref.origin,
                    module: parent,
                });
                let name = module
                    .name
                    .as_deref()
                    .expect("non-root modules should have names");
                format!("{parent_path}::{name}")
            }
            None => "crate".to_string(),
        }
    }

    fn render_source(&self, source: BodySource) -> String {
        let line_column = SourceReader::new(self.project.semantic().db())
            .line_index(source.file_id)
            .expect("source file line index should load while rendering body IR source")
            .line_column_span(source.span);
        format!(
            "{}:{}-{}:{}",
            line_column.start.line + 1,
            line_column.start.column + 1,
            line_column.end.line + 1,
            line_column.end.column + 1,
        )
    }

    fn render_source_text(&self, source: BodySource) -> String {
        SourceReader::new(self.project.semantic().db())
            .text_for_span(source.file_id, source.span)
            .expect("body source text should load")
            .unwrap_or_else(|| "<invalid>".to_string())
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
    }

    fn render_item_generic_args(args: &[rg_item_tree::GenericArg]) -> String {
        if args.is_empty() {
            return String::new();
        }

        format!(
            "<{}>",
            args.iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    fn render_closure_param(param: &ClosureParamData) -> String {
        let annotation = param
            .annotation
            .as_ref()
            .map(|ty| format!(": {ty}"))
            .unwrap_or_default();
        format!(
            "{}{}",
            Self::render_binding_list(&param.bindings),
            annotation
        )
    }

    fn render_pat_list(pats: &[PatId]) -> String {
        if pats.is_empty() {
            return "[]".to_string();
        }

        format!(
            "[{}]",
            pats.iter()
                .map(|pat| format!("p{}", pat.0))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    fn render_pat_binding_mode(mode: PatBindingMode) -> &'static str {
        match (mode.by_ref, mode.mutable) {
            (false, false) => "move",
            (false, true) => "move mut",
            (true, false) => "ref",
            (true, true) => "ref mut",
        }
    }

    fn render_label_suffix(label: Option<&LabelData>) -> String {
        label
            .map(|label| format!(" {}", label.name))
            .unwrap_or_default()
    }

    fn indent(depth: usize) -> String {
        "  ".repeat(depth)
    }

    fn render_binding_list(bindings: &[BindingId]) -> String {
        if bindings.is_empty() {
            return "<none>".to_string();
        }

        bindings
            .iter()
            .map(|binding| format!("v{}", binding.0))
            .collect::<Vec<_>>()
            .join(", ")
    }
}
