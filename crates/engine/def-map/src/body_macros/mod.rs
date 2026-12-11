//! Resolve and expand macros found inside bodies.
//!
//! Body lowering and source queries share this expansion code. It resolves macro names, expands calls,
//! and keeps token origins so nested expansions can still point back to the caller's text.
//! Body lowering turns the generated syntax into Body IR; source queries can inspect it
//! directly when they only need the locations of copied input tokens.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
};

use anyhow::Context as _;
use rg_builtin_proc_macros::BuiltinProcMacro;
use rg_ir_model::{BuiltinMacroExprKind, CrateRef, DefMapRef, ModuleId, ModuleRef, Path};
use rg_item_tree::BuiltinMacroKind;
use rg_macro_runtime::{
    CfgSelect, ExpansionOrigin, ExpansionParseKind, ExpansionSyntax, MacroExpansionRuntime,
    expander_limits,
};
use rg_proc_macro_expander::{ExpanderDefinition, ExpanderResult};
use rg_source::{QueryContext, SourceInput};
use rg_syntax::{AstNode, Parse, SyntaxNode, ast};
use rg_text::Name;
use rg_workspace::{PackageInput, WorkspaceInput};

use self::call::{BodyMacroCallee, BodyMacroInvocation, ResolvedBodyMacroCall};
use super::{DefMapQuery, DefinitionReader, MacroDefinitionView, NameResolutionEnv};
use crate::ExpanderInputNote;
pub use crate::body_macros::{
    call::{BodyMacroCallOrigin, BodyMacroCallSite},
    expanded::{
        BodyMacroExpansionOutcome, BodyMacroExprExpansion, BodyMacroExprExpansionOutcome,
        BodyMacroInputSources, BodyMacroPatExpansionOutcome, BodyMacroStmtExpansionOutcome,
        BodyMacroSyntaxExpansion, BodyMacroTypeExpansionOutcome, ExpandedBodyMacro,
    },
    fragments::CopiedArgumentFragments,
};

mod call;
mod expanded;
mod fragments;

const BODY_MACRO_EXPANSION_DEPTH_LIMIT: usize = 64;

/// A deferred local function resumes at the depth where it was declared. Its calls also
/// count toward the same expander limit as calls already visited in its parent or siblings.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BodyMacroExpansionState {
    depth: usize,
    expander_descendants: Rc<Cell<usize>>,
}

/// Restore the enclosing expansion after lowering one call and all its immediate output.
pub struct BodyMacroExpansionScope {
    state: Rc<RefCell<BodyMacroExpansionState>>,
    previous: BodyMacroExpansionState,
}

impl Drop for BodyMacroExpansionScope {
    fn drop(&mut self) {
        self.state.replace(self.previous.clone());
    }
}

/// Expands body macro calls using frozen def-map visibility.
///
/// Declarative macros return generated syntax. Compiler builtins use the same lookup path, but
/// dispatch to builtin behavior after resolution proves that the callee is a builtin definition.
pub struct BodyMacroExpander<'db, 'txn> {
    db: &'txn QueryContext<'db>,
    def_maps: &'txn DefinitionReader<'db>,
    runtime: MacroExpansionRuntime,
    state: Rc<RefCell<BodyMacroExpansionState>>,
}

impl<'db, 'txn> BodyMacroExpander<'db, 'txn> {
    pub fn new(db: &'txn QueryContext<'db>, def_maps: &'txn DefinitionReader<'db>) -> Self {
        Self {
            db,
            def_maps,
            runtime: MacroExpansionRuntime::default(),
            state: Rc::default(),
        }
    }

    /// Enter one expansion level, or stop at the recursion limit.
    /// Hold the returned guard until all nested calls in this expansion have been visited.
    pub fn expansion_scope(&self) -> Option<BodyMacroExpansionScope> {
        let mut state = self.expansion_state();
        if state.depth >= BODY_MACRO_EXPANSION_DEPTH_LIMIT {
            return None;
        }
        state.depth += 1;
        Some(self.resume_expansion(state))
    }

    pub fn expansion_state(&self) -> BodyMacroExpansionState {
        self.state.borrow().clone()
    }

    pub fn resume_expansion(&self, state: BodyMacroExpansionState) -> BodyMacroExpansionScope {
        let previous = self.state.replace(state);
        BodyMacroExpansionScope {
            state: Rc::clone(&self.state),
            previous,
        }
    }

    /// An expander invoked by ordinary Rust starts a new count. Every call produced by that
    /// expansion shares it, even if a generated function's body is visited later.
    fn reserve_expander_call(&self, origin: ExpansionOrigin, callee: &BodyMacroCallee<'_>) -> bool {
        let mut state = self.state.borrow_mut();
        if origin.is_from_proc_expander() {
            let used = state.expander_descendants.get();
            if used >= expander_limits::MAX_DESCENDANT_CALLS {
                return false;
            }
            state.expander_descendants.set(used + 1);
        } else if matches!(callee, BodyMacroCallee::ProcExpander(..)) {
            state.expander_descendants = Rc::default();
        }
        true
    }

    /// Resolves one expression-position macro call to generated syntax or a builtin marker.
    ///
    /// e.g.:
    /// ```rust,ignore
    /// let value = make_expr!(input);
    /// let args = format_args!("value = {}", value);
    /// ```
    pub fn expand_expr_call(
        &mut self,
        site: BodyMacroCallSite<'_>,
        ast_call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroExprExpansionOutcome>> {
        let query = DefMapQuery::new(self.def_maps);
        let Some(resolved_call) = self.resolve_body_macro_call(&query, &site, ast_call)? else {
            return Ok(None);
        };
        let definition = resolved_call.definition();
        if !self.reserve_expander_call(site.expansion_origin(), &resolved_call.callee) {
            return Ok(Some(BodyMacroExpansionOutcome::new(definition, None)));
        }

        if let BodyMacroCallee::Builtin {
            kind: BuiltinMacroKind::Expr(kind),
            ..
        } = &resolved_call.callee
        {
            let arguments = match kind {
                BuiltinMacroExprKind::Assert
                | BuiltinMacroExprKind::FormatArgs
                | BuiltinMacroExprKind::FormatArgsNl => resolved_call
                    .invocation(&site, ast_call)
                    .and_then(|invocation| {
                        let expansion = ExpansionSyntax::from_builtin_arguments(
                            invocation.args(),
                            site.expansion_origin(),
                        )?;
                        let mapped = ExpandedBodyMacro::from_expansion(
                            expansion,
                            invocation.input_sources(),
                            invocation.call_site(),
                            site.dollar_crate_for_expansion()?,
                        );
                        mapped.cast_root_or_child::<ast::FormatArgsExpr>()
                    }),
                _ => None,
            };
            let expansion = BodyMacroExprExpansion::builtin(
                *kind,
                arguments,
                *kind == BuiltinMacroExprKind::Assert
                    && site.assert_formats_single_message(ast_call),
            );
            return Ok(Some(BodyMacroExpansionOutcome::new(
                definition,
                Some(expansion),
            )));
        }

        let Some(expanded) = self.expand_resolved_syntax::<ast::Expr>(
            &resolved_call,
            &site,
            ast_call,
            ExpansionParseKind::Expr,
        )?
        else {
            return Ok(Some(BodyMacroExpansionOutcome::new(definition, None)));
        };
        Ok(Some(expanded.map_expansion(|expansion| {
            Some(match expansion {
                BodyMacroSyntaxExpansion::Rust(syntax) => BodyMacroExprExpansion::Expanded(syntax),
                BodyMacroSyntaxExpansion::Opaque(ty) => BodyMacroExprExpansion::Opaque(ty),
            })
        })))
    }

    /// Expands one statement-position macro call to generated statement-list syntax.
    ///
    /// e.g.:
    /// ```rust,ignore
    /// fn update(input: Input) {
    ///     make_statements!(input);
    /// }
    /// ```
    pub fn expand_stmt_call(
        &mut self,
        site: BodyMacroCallSite<'_>,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroStmtExpansionOutcome>> {
        self.expand_call_syntax_as(&site, call, ExpansionParseKind::Statements)
    }

    /// Expands one pattern-position macro call to generated pattern syntax.
    ///
    /// e.g.:
    /// ```rust,ignore
    /// let make_pattern!(left, right) = pair;
    /// ```
    pub fn expand_pat_call(
        &mut self,
        site: BodyMacroCallSite<'_>,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroPatExpansionOutcome>> {
        Ok(self
            .expand_call_syntax_as(&site, call, ExpansionParseKind::Pattern)?
            .map(|outcome| outcome.map_expansion(BodyMacroSyntaxExpansion::into_rust)))
    }

    /// Expands one type-position macro call to generated type syntax.
    ///
    /// e.g.:
    /// ```rust,ignore
    /// let value: make_type!() = input;
    /// ```
    pub fn expand_type_call(
        &mut self,
        site: BodyMacroCallSite<'_>,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<BodyMacroTypeExpansionOutcome>> {
        Ok(self
            .expand_call_syntax_as(&site, call, ExpansionParseKind::Type)?
            .map(|outcome| outcome.map_expansion(BodyMacroSyntaxExpansion::into_rust)))
    }

    /// Statements, patterns and types all consume generated syntax in their own position.
    fn expand_call_syntax_as<N: AstNode>(
        &mut self,
        site: &BodyMacroCallSite<'_>,
        call: &ast::MacroCall,
        parse_kind: ExpansionParseKind,
    ) -> anyhow::Result<Option<BodyMacroExpansionOutcome<BodyMacroSyntaxExpansion<N>>>> {
        let query = DefMapQuery::new(self.def_maps);
        let Some(resolved) = self.resolve_body_macro_call(&query, site, call)? else {
            return Ok(None);
        };
        let empty = BodyMacroExpansionOutcome::new(resolved.definition(), None);
        if !self.reserve_expander_call(site.expansion_origin(), &resolved.callee) {
            return Ok(Some(empty));
        }
        Ok(Some(
            self.expand_resolved_syntax(&resolved, site, call, parse_kind)?
                .unwrap_or(empty),
        ))
    }

    /// Once lookup and the recursion check succeed, all four body positions expand
    /// the same invocation and keep its original input spans.
    fn expand_resolved_syntax<N: AstNode>(
        &mut self,
        resolved: &ResolvedBodyMacroCall<'_>,
        site: &BodyMacroCallSite<'_>,
        call: &ast::MacroCall,
        parse_kind: ExpansionParseKind,
    ) -> anyhow::Result<Option<BodyMacroExpansionOutcome<BodyMacroSyntaxExpansion<N>>>> {
        let invocation = || resolved.invocation(site, call);
        let syntax = match &resolved.callee {
            BodyMacroCallee::ProcExpander(definition, expander) => {
                let Some(invocation) = invocation() else {
                    return Ok(None);
                };
                return self.expand_proc_macro_body(
                    &invocation,
                    site,
                    *definition,
                    expander,
                    parse_kind,
                );
            }
            BodyMacroCallee::Declarative(definition) => invocation().and_then(|invocation| {
                self.expand_call_output(
                    &invocation,
                    site.expansion_origin(),
                    *definition,
                    parse_kind,
                )
            }),
            BodyMacroCallee::Builtin {
                kind: BuiltinMacroKind::CfgSelect,
                ..
            } => invocation()
                .and_then(|invocation| Self::expand_cfg_select(&invocation, site, parse_kind)),
            BodyMacroCallee::Builtin { .. } | BodyMacroCallee::ProcMacroWithoutExpander(_) => {
                return Ok(None);
            }
        };
        Ok(syntax.map(|syntax| {
            BodyMacroExpansionOutcome::new(
                resolved.definition(),
                syntax
                    .cast_root_or_child::<N>()
                    .map(BodyMacroSyntaxExpansion::Rust),
            )
        }))
    }

    fn resolve_body_macro_call<'a>(
        &self,
        query: &'a DefMapQuery<&DefinitionReader<'_>>,
        site: &BodyMacroCallSite<'_>,
        call: &ast::MacroCall,
    ) -> anyhow::Result<Option<ResolvedBodyMacroCall<'a>>> {
        let path_text = match site.path_text(call) {
            Some(path_text) => path_text,
            None => return Ok(None),
        };
        // A leading `$crate` can have come through several expansions. Resolve its defining
        // crate from the token map before converting the textual path.
        let Some(path) = Path::from_text(&path_text, site.dollar_crate_for_path(call)) else {
            return Ok(None);
        };
        let resolved = Self::resolve_macro_definition(query, site.module(), &path)
            .context("while attempting to resolve body macro call")?;

        let Some(resolved) = resolved else {
            return Ok(None);
        };
        let callee = match resolved.data.builtin {
            Some(kind) => BodyMacroCallee::Builtin {
                def_ref: resolved.def_ref,
                kind,
            },
            None if resolved.is_proc_macro() => match resolved.expander_definition(self.db)? {
                Some(definition) => BodyMacroCallee::ProcExpander(resolved, definition),
                None => BodyMacroCallee::ProcMacroWithoutExpander(resolved.def_ref),
            },
            None => BodyMacroCallee::Declarative(resolved),
        };

        Ok(Some(ResolvedBodyMacroCall::new(path_text, callee)))
    }

    fn expand_cfg_select(
        invocation: &BodyMacroInvocation,
        site: &BodyMacroCallSite<'_>,
        parse_kind: ExpansionParseKind,
    ) -> Option<ExpandedBodyMacro<Parse<SyntaxNode>>> {
        let cfg = site.cfg()?;
        let cfg_select = CfgSelect::parse(invocation.args())?;
        let arm = cfg_select
            .arms()
            .iter()
            .find(|arm| cfg.is_predicate_enabled(&arm.predicate))?;
        let expansion = site
            .expansion_origin()
            .parse(arm.payload.clone(), parse_kind)?;

        Some(ExpandedBodyMacro::from_expansion(
            expansion,
            invocation.input_sources(),
            invocation.call_site(),
            site.dollar_crate_for_expansion()?,
        ))
    }

    /// Keep the result and the input reads separate until body lowering can put both
    /// in the caller's scope. For `opaque(Row)` with `expr(user.id)`, the result
    /// carries the type `Row` and the read gives `user.id` its own expression to analyze.
    fn expand_proc_macro_body<N: AstNode>(
        &mut self,
        invocation: &BodyMacroInvocation,
        site: &BodyMacroCallSite<'_>,
        resolved: MacroDefinitionView<'_>,
        definition: &Arc<ExpanderDefinition>,
        position: ExpansionParseKind,
    ) -> anyhow::Result<Option<BodyMacroExpansionOutcome<BodyMacroSyntaxExpansion<N>>>> {
        let Some(expander) = self.runtime.expander(resolved.def_ref, definition) else {
            return Ok(None);
        };
        let Some(mut syntax) = expander
            .body_syntax(
                invocation.args(),
                invocation.call_site(),
                site.cfg(),
                position,
            )
            .ok()
            .flatten()
        else {
            return Ok(None);
        };
        // Keep the rule's reads and hover notes. A built-in can fill in an
        // unknown result when it understands the call and its project data.
        if matches!(syntax.output, ExpanderResult::Unknown)
            && let Some(builtin) = resolved.builtin_proc_macro(self.db)?
            && let Some(generated) =
                self.expand_builtin_body(builtin, invocation, site, position)?
        {
            syntax.output = ExpanderResult::Rust(generated);
        }
        let mapped = |syntax| {
            ExpandedBodyMacro::from_expansion(
                syntax,
                invocation.input_sources(),
                invocation.call_site(),
                resolved.data.dollar_crate,
            )
        };
        let Some(reads) = syntax
            .reads
            .into_iter()
            .map(|s| mapped(s).cast_root_or_child::<ast::Expr>())
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(None);
        };
        Ok(Some(BodyMacroExpansionOutcome {
            definition: resolved.def_ref,
            expansion: match syntax.output {
                ExpanderResult::Rust(output) => mapped(output)
                    .cast_root_or_child::<N>()
                    .map(BodyMacroSyntaxExpansion::Rust),
                ExpanderResult::Opaque(ty) => mapped(ty)
                    .cast_root_or_child::<ast::Type>()
                    .map(BodyMacroSyntaxExpansion::Opaque),
                ExpanderResult::Unknown => None,
            },
            notes: syntax
                .notes
                .into_iter()
                .filter_map(|note| {
                    let span = invocation
                        .input_sources()
                        .argument_span(invocation.call_site(), note.token)?;
                    Some(ExpanderInputNote::new(
                        site.module(),
                        site.source().file_id,
                        span,
                        resolved.def_ref,
                        note,
                    ))
                })
                .collect(),
            reads,
        }))
    }

    /// Give the built-in access to files through this query's input view.
    /// For `sqlx::query!`, the package root belongs to the code calling the
    /// macro, even though the proc-macro export comes from `sqlx-macros`.
    fn expand_builtin_body(
        &self,
        builtin: BuiltinProcMacro,
        invocation: &BodyMacroInvocation,
        site: &BodyMacroCallSite<'_>,
        position: ExpansionParseKind,
    ) -> anyhow::Result<Option<ExpansionSyntax>> {
        let Some(caller) = site.crate_ref() else {
            return Ok(None);
        };
        let package = PackageInput::at(caller.package).root_dir(self.db)?;
        let workspace = WorkspaceInput::at(()).root_dir(self.db)?;
        let (Some(package), Some(workspace)) =
            (package.into_os_string(), workspace.into_os_string())
        else {
            return Ok(None);
        };
        builtin.expand(
            invocation.args(),
            invocation.call_site(),
            position,
            &PathBuf::from(package),
            &PathBuf::from(workspace),
            |path| {
                // Track missing files too. A later input view may include a
                // cache file that was missing when this body was analyzed.
                if let Some(file) = SourceInput::file_at(self.db, path)?
                    && SourceInput::is_readable(self.db, file)?
                {
                    Ok(Some(SourceInput::entry(self.db, file)?.text()?))
                } else {
                    Ok(None)
                }
            },
        )
    }

    fn expand_call_output(
        &mut self,
        invocation: &BodyMacroInvocation,
        expansion_origin: ExpansionOrigin,
        resolved: MacroDefinitionView<'_>,
        parse_kind: ExpansionParseKind,
    ) -> Option<ExpandedBodyMacro<Parse<SyntaxNode>>> {
        let request = invocation.expansion_request(
            resolved.def_ref,
            resolved.declarative_definition()?,
            parse_kind,
            expansion_origin,
        );
        let expansion = self.runtime.expand_now(request)?;

        Some(ExpandedBodyMacro::from_expansion(
            expansion,
            invocation.input_sources(),
            invocation.call_site(),
            resolved.data.dollar_crate,
        ))
    }

    fn resolve_macro_definition<'a>(
        query: &'a DefMapQuery<&DefinitionReader<'_>>,
        module: ModuleRef,
        path: &Path,
    ) -> anyhow::Result<Option<MacroDefinitionView<'a>>> {
        // Body expansion is crate-local. Synthetic body modules resolve through their semantic
        // fallback before reaching this facade.
        let Some(crate_ref) = module.origin.as_crate_ref() else {
            return Ok(None);
        };

        if let Some(name) = path.relative_single_name() {
            return Self::resolve_single_name_macro(query, crate_ref, module.module, name);
        }

        let binding = query
            .name_resolver()
            .macro_binding(module, path)
            .context("while attempting to resolve qualified body macro path")?;
        let Some(binding) = binding else {
            return Ok(None);
        };
        query
            .macro_definition_view(binding.def)
            .context("while attempting to fetch body macro definition")
    }

    fn resolve_single_name_macro<'a>(
        query: &'a DefMapQuery<&DefinitionReader<'_>>,
        crate_ref: CrateRef,
        module: ModuleId,
        name: &Name,
    ) -> anyhow::Result<Option<MacroDefinitionView<'a>>> {
        let importing_module = ModuleRef {
            origin: DefMapRef::Crate(crate_ref),
            module,
        };
        let mut module_scope_modules = Vec::new();
        let mut current = Some(module);

        // Note: Body macro expansion intentionally uses the frozen module graph as an approximation
        // of item-position macro visibility. We do not model body-specific textual ordering here:
        // doing so would require cross-body statement order and nested body macro scope tracking,
        // while real projects overwhelmingly use macros that are already module-visible.
        while let Some(module) = current {
            let module_ref = ModuleRef {
                origin: DefMapRef::Crate(crate_ref),
                module,
            };
            module_scope_modules.push(module_ref);

            current = NameResolutionEnv::module_metadata(query, module_ref)
                .context("while attempting to fetch parent module for body macro lookup")?
                .and_then(|module| module.parent);
        }

        let bindings = query
            .name_resolver()
            .visible_unqualified_macro_bindings(importing_module, module_scope_modules, name)
            .context("while attempting to resolve unqualified body macro")?;

        let Some(binding) = bindings.module_scope.or(bindings.standard_prelude) else {
            return Ok(None);
        };
        query
            .macro_definition_view(binding.def)
            .context("while attempting to fetch body macro definition")
    }
}
