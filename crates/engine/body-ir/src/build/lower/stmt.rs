//! Lowering for function parameters, blocks, statements, and body-local items.

use rg_def_map::BodyMacroSyntaxExpansion;
use rg_ir_model::{ExprId, Mutability, ScopeId, StmtId};
use rg_item_tree::{ItemLowering, ItemNode, LoweredItem, SelfParamKind};
use rg_syntax::{
    AstNode as _,
    ast::{self, HasName as _},
};
use rg_text::Name;

use super::body::BodyLowering;
use crate::body::{
    BindingData, BindingKind, BodySource, ExprBlockKind, ExprKind, FunctionParamData, StmtData,
    StmtKind,
};

impl BodyLowering<'_> {
    pub(super) fn lower_params(
        &mut self,
        param_list: Option<ast::ParamList>,
        param_scope: ScopeId,
    ) -> Vec<FunctionParamData> {
        let Some(param_list) = param_list else {
            return Vec::new();
        };

        let mut params = Vec::new();
        if let Some(self_param) = param_list.self_param()
            && let Some(self_param) = self.cfg.enabled_syntax(self_param)
        {
            params.push(self.lower_self_param(self_param, param_scope));
        }

        for param in param_list.params() {
            let Some(param) = self.cfg.enabled_syntax(param) else {
                continue;
            };
            params.push(self.lower_param(param, param_scope));
        }

        params
    }

    fn lower_self_param(&mut self, param: ast::SelfParam, scope: ScopeId) -> FunctionParamData {
        let source = self.source_id(param.syntax());
        let annotation = param.ty().map(|ty| self.lower_type_ref(ty, scope));
        let self_kind = if annotation.is_some() {
            SelfParamKind::Explicit
        } else if param.amp_token().is_some() {
            SelfParamKind::Reference {
                mutability: Mutability::from_mut_token(param.mut_token().is_some()),
            }
        } else {
            SelfParamKind::Value
        };
        let name_location = param
            .name()
            .map(|name| self.source_location(name.syntax().text_range()))
            .or(Some(source));
        let binding = self.builder.alloc_binding(BindingData {
            source,
            name_location,
            scope,
            kind: BindingKind::SelfParam(self_kind),
            name: Some(Name::new("self")),
            annotation: annotation.clone(),
        });

        FunctionParamData {
            source,
            pat: None,
            bindings: vec![binding],
            annotation,
        }
    }

    fn lower_param(&mut self, param: ast::Param, scope: ScopeId) -> FunctionParamData {
        let source = self.source_id(param.syntax());
        let annotation = param.ty().map(|ty| self.lower_type_ref(ty, scope));
        let (pat, bindings) = match param.pat() {
            Some(pat) => self.lower_pat(pat, scope, BindingKind::Param, annotation.clone()),
            None => (
                None,
                vec![self.builder.alloc_binding(BindingData {
                    source,
                    name_location: None,
                    scope,
                    kind: BindingKind::Param,
                    name: None,
                    annotation: annotation.clone(),
                })],
            ),
        };

        FunctionParamData {
            source,
            pat,
            bindings,
            annotation,
        }
    }

    pub(super) fn lower_block_expr(
        &mut self,
        block: ast::BlockExpr,
        parent_scope: ScopeId,
    ) -> ExprId {
        let mut statements = Vec::new();
        let kind = self.lower_block_kind(&block, parent_scope);
        let block_scope = self.builder.alloc_scope(Some(parent_scope));
        let mut tail = None;
        let source = self.fragment_source(block.syntax());
        let location = self.builder.sources.record(source);
        let mut scope_location = location;

        if let Some(stmt_list) = block.stmt_list() {
            // In `async move $body`, the whole expression is generated. The copied
            // braces still tell us which scope owns a blank line between statements.
            if !source.location().is_exact() {
                let inner = self.fragment_source(stmt_list.syntax());
                if inner.location().is_exact() {
                    scope_location = self.builder.sources.record(inner);
                }
            }
            let mut active_statements = stmt_list
                .statements()
                .filter_map(|statement| self.cfg_enabled_statement(statement))
                .collect::<Vec<_>>();
            let active_tail = stmt_list
                .tail_expr()
                .and_then(|tail_expr| self.cfg.enabled_syntax(tail_expr));

            // Apply cfg before deciding the final block shape. If the written tail is inactive,
            // a preceding expression statement without a semicolon becomes the semantic tail.
            let promoted_tail = active_tail.or_else(|| {
                let statement = active_statements.last()?;
                let ast::Stmt::ExprStmt(statement) = statement else {
                    return None;
                };
                if statement.semicolon_token().is_some() {
                    return None;
                }

                let expr = statement.expr()?;
                active_statements.pop();
                Some(expr)
            });

            for statement in active_statements {
                self.lower_active_statement(statement, block_scope, &mut statements);
            }
            if let Some(tail_expr) = promoted_tail {
                tail = Some(self.lower_expr(tail_expr, block_scope));
            }
        }

        let label = self.lower_label(block.label());
        self.alloc_expr_at(
            location,
            block_scope,
            ExprKind::Block {
                kind,
                label,
                scope_location,
                statements,
                tail,
            },
        )
    }

    // Read block modifier tokens directly so `move` stays attached to async/gen blocks.
    fn lower_block_kind(&mut self, block: &ast::BlockExpr, scope: ScopeId) -> ExprBlockKind {
        let move_capture = block.move_token().is_some();

        if block.gen_token().is_some() {
            return if block.async_token().is_some() {
                ExprBlockKind::AsyncGen { move_capture }
            } else {
                ExprBlockKind::Gen { move_capture }
            };
        }

        if block.async_token().is_some() {
            return ExprBlockKind::Async { move_capture };
        }

        if block.unsafe_token().is_some() {
            return ExprBlockKind::Unsafe;
        }

        if let Some(modifier) = block.try_block_modifier()
            && modifier.try_token().is_some()
        {
            return ExprBlockKind::Try {
                bikeshed: modifier.bikeshed_token().is_some(),
                result_ty: modifier.ty().map(|ty| self.lower_type_ref(ty, scope)),
            };
        }

        if block.const_token().is_some() {
            return ExprBlockKind::Const;
        }

        ExprBlockKind::Plain
    }

    /// Lower one source statement into the surrounding block statement list.
    ///
    /// Most syntax statements append exactly one `StmtId`. Macro expression statements are the
    /// exception: `make_stmts!();` can expand to many generated statements or none at all.
    fn lower_statement(
        &mut self,
        statement: ast::Stmt,
        scope: ScopeId,
        statements: &mut Vec<StmtId>,
    ) {
        // Body syntax bypasses item-tree cfg filtering, so statement-level gates are applied
        // before the statement can introduce bindings or body-local items.
        let Some(statement) = self.cfg_enabled_statement(statement) else {
            return;
        };

        self.lower_active_statement(statement, scope, statements);
    }

    // Block lowering can cfg-normalize a statement list before lowering it. This entry point keeps
    // that path from re-checking cfg while preserving the ordinary statement lowering behavior.
    fn lower_active_statement(
        &mut self,
        statement: ast::Stmt,
        scope: ScopeId,
        statements: &mut Vec<StmtId>,
    ) {
        match statement {
            ast::Stmt::LetStmt(statement) => {
                statements.push(self.lower_let_statement(statement, scope));
            }
            ast::Stmt::ExprStmt(statement) => {
                if self.lower_macro_expr_statement(&statement, scope, statements) {
                    return;
                }

                let expr = statement.expr().map(|expr| self.lower_expr(expr, scope));
                statements.push(self.alloc_expr_statement(
                    self.source(statement.syntax()),
                    expr,
                    statement.semicolon_token().is_some(),
                ));
            }
            ast::Stmt::Item(item) => {
                statements.push(self.lower_item_statement(item, scope));
            }
        }
    }

    fn cfg_enabled_statement(&self, statement: ast::Stmt) -> Option<ast::Stmt> {
        let enabled = match &statement {
            ast::Stmt::LetStmt(statement) => self.cfg.is_syntax_enabled(statement),
            ast::Stmt::ExprStmt(statement) => match statement.expr() {
                Some(expr) => self.cfg.is_syntax_enabled(&expr),
                None => true,
            },
            ast::Stmt::Item(item) => self.cfg.is_syntax_enabled(item),
        };

        enabled.then_some(statement)
    }

    /// Try to lower an expression statement as a statement-position macro expansion.
    ///
    /// Returns `true` only after the macro expansion has been fully spliced into `statements`.
    /// Returning `false` tells the caller to lower the original expression statement normally.
    ///
    /// Example: `make_steps!(input);` can expand to two `let` statements, both lowered in the
    /// caller's block scope and both recorded at the original macro call source span.
    fn lower_macro_expr_statement(
        &mut self,
        statement: &ast::ExprStmt,
        scope: ScopeId,
        statements: &mut Vec<StmtId>,
    ) -> bool {
        // Only statement syntax gets `MacroStmts` treatment here. Macro calls in initializers,
        // operands, or block tails keep using the expression-position expansion path.
        let Some(ast::Expr::MacroExpr(expr)) = statement.expr() else {
            return false;
        };
        let Some(call) = expr.macro_call() else {
            return false;
        };

        // The scope guard covers lowering of the generated statements too, so recursive
        // statement macros consume the same depth budget as expression macros.
        let call_source = self.fragment_source(expr.syntax());
        let Some(_expansion_scope) = self.macro_expansion.expansion_scope() else {
            return false;
        };
        let module = self.macro_resolution_module();
        let origin = self.macro_call_origin();

        // Statement expansion is best-effort just like expression expansion. A failed expansion
        // falls back to the original macro expression statement so Body IR remains buildable.
        let Some(outcome) = self
            .macro_expansion
            .expand_stmt_call(module, call_source, origin.clone(), &call)
            .ok()
            .flatten()
        else {
            return false;
        };
        if outcome.expansion.is_none() && outcome.reads.is_empty() && outcome.notes.is_empty() {
            return false;
        }
        let Some(expanded) = self.record_macro_outcome(call_source, &call, origin, scope, outcome)
        else {
            return true;
        };
        let tail = match expanded {
            BodyMacroSyntaxExpansion::Rust(expanded) => {
                // Keep copied argument locations while lowering statements and the optional tail.
                self.with_expanded_macro(call_source, expanded, |this, expanded| {
                    for generated in expanded.statements() {
                        this.lower_statement(generated, scope, statements);
                    }
                    expanded.expr().map(|expr| this.lower_expr(expr, scope))
                })
            }
            BodyMacroSyntaxExpansion::Opaque(ty) => {
                Some(self.lower_opaque_macro_result(call_source, ty, scope))
            }
        };

        // A generated tail and a single opaque value both use the written call's semicolon.
        if let Some(expr) = tail {
            statements.push(self.alloc_expr_statement(
                call_source,
                Some(expr),
                statement.semicolon_token().is_some(),
            ));
        }

        true
    }

    pub(super) fn alloc_expr_statement(
        &mut self,
        source: BodySource,
        expr: Option<ExprId>,
        has_semicolon: bool,
    ) -> StmtId {
        let source = self.builder.sources.record(source);
        self.builder.alloc_statement(StmtData {
            source,
            kind: match expr {
                Some(expr) => StmtKind::Expr {
                    expr,
                    has_semicolon,
                },
                None => StmtKind::ItemIgnored,
            },
        })
    }

    fn lower_item_statement(&mut self, item: ast::Item, scope: ScopeId) -> StmtId {
        let source = self.source_id(item.syntax());

        let kind = self
            .lower_source_item(&item)
            .map(|node| self.builder.alloc_scope_source_item(scope, node, source))
            .map(|item| StmtKind::Item { item })
            .unwrap_or(StmtKind::ItemIgnored);
        self.builder.alloc_statement(StmtData { source, kind })
    }

    fn lower_let_statement(&mut self, statement: ast::LetStmt, scope: ScopeId) -> StmtId {
        // Initializers and `let else` blocks cannot see bindings introduced by the successful
        // pattern, so lower them before allocating those bindings.
        let initializer = statement
            .initializer()
            .map(|initializer| self.lower_expr(initializer, scope));
        let else_branch = statement
            .let_else()
            .and_then(|else_branch| else_branch.block_expr())
            .map(|block| self.lower_block_expr(block, scope));
        let annotation = statement.ty().map(|ty| self.lower_type_ref(ty, scope));
        let bindings = statement
            .pat()
            .map(|pat| self.lower_pat(pat, scope, BindingKind::Let, annotation.clone()))
            .unwrap_or_default();
        let (pat, bindings) = bindings;

        // A copied `let` gives completion a scope even before the type or initializer
        // has a name of its own, as in `let x: $0 = value;`.
        let source = self.source_location(statement.syntax().text_range());
        self.builder.alloc_statement(StmtData {
            source,
            kind: StmtKind::Let {
                scope,
                pat,
                bindings,
                annotation,
                initializer,
                else_branch,
            },
        })
    }

    fn lower_source_item(&mut self, item: &ast::Item) -> Option<ItemNode> {
        let children = ItemLowering::lower_children(item, |child| {
            let child = self.cfg.enabled_syntax(child)?;
            let node = self.lower_source_item(&child)?;
            let location = node.location;
            Some(self.builder.alloc_scopeless_source_item(node, location))
        });
        let lowering = ItemLowering {
            file_id: self.source(item.syntax()).file_id,
            dollar_crate: self.dollar_crate(),
            // TODO: Retain body-local macro definitions when local macro lookup can use them.
            macro_spans: None,
        };
        let LoweredItem { node, body_range } =
            self.with_sources(|source| lowering.lower(item, children, source))?;
        if body_range.is_some() {
            self.defer_generated_body(node.location, item.syntax());
        }
        Some(node)
    }
}
