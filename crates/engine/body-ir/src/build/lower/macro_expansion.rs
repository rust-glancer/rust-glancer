//! Body-local macro expansion state used while lowering syntax into Body IR.
//!
//! Body lowering is otherwise a mechanical syntax-to-IR pass. This module is the narrow adapter
//! that lets it ask def-map for macro expansion while keeping the expansion cache, parse package,
//! and recursion guard outside the lowering context itself.

use rg_cfg_eval::CfgEvaluator;
use rg_def_map::{
    BodyMacroCallOrigin, BodyMacroCallSite, BodyMacroExpander as DefMapBodyMacroExpander,
    BodyMacroExpansionScope, BodyMacroExpansionState, BodyMacroExprExpansionOutcome,
    BodyMacroPatExpansionOutcome, BodyMacroStmtExpansionOutcome, BodyMacroTypeExpansionOutcome,
    DefMapSource, DefinitionReader, FunctionAttributeInputs,
};
use rg_ir_model::{DefMapRef, ModuleRef};
use rg_item_tree::ItemLowering;
use rg_semantic_ir::ItemSourceView;
use rg_source::QueryContext;
use rg_syntax::{AstNode as _, SyntaxNode, ast, ast::HasAttrs as _};
use rg_text::RustEdition;
use rg_workspace::PackageInput;

use super::task::{BodyLoweringTask, BodyTaskSource};
use crate::body::{BodyOwner, BodySource};

pub(crate) trait BodyMacroExpansionContext {
    /// Enter one nested expansion step, returning `None` when the recursion cap is reached.
    ///
    /// Example: lowering `recurse!()` enters a scope before expanding the call. If the expansion
    /// produces another `recurse!()`, nested lowering asks for another scope until the cap is hit
    /// and the caller keeps the original macro as an unknown expression or statement.
    fn expansion_scope(&self) -> Option<BodyMacroExpansionScope>;
    fn expansion_state(&self) -> BodyMacroExpansionState;

    /// Expand an expression macro call or classify a known compiler builtin.
    ///
    /// Example: `let value = make_expr!(input);` asks for generated `ast::Expr` syntax, while
    /// `format_args!("hi")` can lower to a builtin expression when macro lookup identifies a
    /// compiler builtin. If neither path succeeds, expression lowering falls back to the original
    /// macro expression.
    fn expand_expr_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroExprExpansionOutcome>>;

    /// Expand a macro call as statement-list syntax, leaving lowering to splice the result.
    ///
    /// Example: `make_stmts!(input);` asks for `ast::MacroStmts`. Block lowering then splices the
    /// generated statements, and an empty expansion contributes no placeholder statement.
    fn expand_stmt_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroStmtExpansionOutcome>>;

    /// Expand a macro call as pattern syntax, leaving lowering to preserve binding semantics.
    ///
    /// Example: `let bind_pair!(left, right) = value;` asks for an `ast::Pat`. Pattern lowering
    /// then applies the same binding rules that a handwritten tuple or identifier pattern would.
    fn expand_pat_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroPatExpansionOutcome>>;

    /// Expand a macro call as type syntax, leaving lowering to preserve the fallback type.
    ///
    /// Example: `let value: make_ty!() = input;` asks for an `ast::Type`. Type lowering then
    /// lowers the generated type under the original macro call source span.
    fn expand_type_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroTypeExpansionOutcome>>;
}

/// Keeps macro expansion cache and recursion policy out of the mechanical body lowering context.
pub(crate) struct BodyMacroExpansion<'ctx, 'db> {
    db: &'ctx QueryContext<'db>,
    edition: RustEdition,
    expander: DefMapBodyMacroExpander<'db, 'ctx>,
    cfg: CfgEvaluator<'ctx>,
}

impl<'ctx, 'db> BodyMacroExpansion<'ctx, 'db> {
    pub(crate) fn new(
        db: &'ctx QueryContext<'db>,
        edition: RustEdition,
        def_maps: &'ctx DefinitionReader<'db>,
        cfg: CfgEvaluator<'ctx>,
    ) -> Self {
        Self {
            db,
            edition,
            expander: DefMapBodyMacroExpander::new(db, def_maps),
            cfg,
        }
    }

    /// A macro can emit `fn next() { recurse!(); }` and defer the next call to a new
    /// body task. Resume the enclosing expansion's depth and remaining calls for that task.
    pub(super) fn resume_task(&self, task: &BodyLoweringTask) -> BodyMacroExpansionScope {
        let state = match &task.source {
            BodyTaskSource::Generated(task) => task.expansion_state.clone(),
            BodyTaskSource::File { .. } => BodyMacroExpansionState::default(),
        };
        self.expander.resume_expansion(state)
    }

    /// Module and associated functions already have their attribute inputs from item collection.
    /// For a function inside a block, a `use` in that block can name the attribute, so evaluate
    /// it here after the enclosing body's items have been collected.
    pub(super) fn function_attribute_inputs(
        &mut self,
        task: &BodyLoweringTask,
        node: &SyntaxNode,
        source: BodySource,
        definitions: &dyn DefMapSource,
    ) -> anyhow::Result<FunctionAttributeInputs> {
        let BodyOwner::Function(function) = task.owner else {
            return Ok(FunctionAttributeInputs::default());
        };
        let Some(syntax) = ast::Fn::cast(node.clone()) else {
            return Ok(FunctionAttributeInputs::default());
        };
        if !syntax
            .attrs()
            .filter_map(|attr| attr.meta())
            .any(ItemLowering::may_be_macro_attribute)
            || !PackageInput::at(function.store.origin.origin_crate().package)
                .expanders_in_dependencies(self.db)?
        {
            return Ok(FunctionAttributeInputs::default());
        }

        match function.store.origin {
            DefMapRef::Crate(krate) => {
                let store =
                    ItemSourceView::expander_input_store(self.db, krate, function.store.id)?;
                Ok(FunctionAttributeInputs {
                    expressions: store.expander_body_expressions(self.db, task.item)?,
                    // Item source queries already expose these functions' hover notes.
                    notes: Vec::new(),
                })
            }
            DefMapRef::Body(_) if source.is_written() => self
                .call_site(task.owner_module, source, BodyMacroCallOrigin::Source)
                .with_cfg(self.cfg)
                .local_function_inputs(
                    syntax,
                    task.fallback_module,
                    definitions,
                    &mut self.expander,
                ),
            DefMapRef::Body(_) => Ok(FunctionAttributeInputs::default()),
        }
    }

    fn call_site(
        &self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
    ) -> BodyMacroCallSite<'ctx> {
        BodyMacroCallSite::new(module, source, origin, self.edition)
    }
}

impl BodyMacroExpansionContext for BodyMacroExpansion<'_, '_> {
    fn expansion_scope(&self) -> Option<BodyMacroExpansionScope> {
        self.expander.expansion_scope()
    }

    fn expansion_state(&self) -> BodyMacroExpansionState {
        self.expander.expansion_state()
    }

    fn expand_expr_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroExprExpansionOutcome>> {
        let site = self.call_site(module, source, origin).with_cfg(self.cfg);
        self.expander.expand_expr_call(site, call)
    }

    fn expand_stmt_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroStmtExpansionOutcome>> {
        let site = self.call_site(module, source, origin).with_cfg(self.cfg);
        self.expander.expand_stmt_call(site, call)
    }

    fn expand_pat_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroPatExpansionOutcome>> {
        let site = self.call_site(module, source, origin);
        self.expander.expand_pat_call(site, call)
    }

    fn expand_type_call(
        &mut self,
        module: ModuleRef,
        source: BodySource,
        origin: BodyMacroCallOrigin,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroTypeExpansionOutcome>> {
        let site = self.call_site(module, source, origin);
        self.expander.expand_type_call(site, call)
    }
}
