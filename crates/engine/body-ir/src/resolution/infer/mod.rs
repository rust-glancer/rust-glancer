//! Recursive body inference and the temporary state used to produce durable body facts.
//!
//! The context starts with parameter types, then walks expressions and patterns from the body root.
//! Each expression records its type and connects it to its children through shared inference
//! variables. Later evidence can travel through those variables without walking the syntax again.
//!
//! `state` keeps these relationships, `call` retains each selected function's live generic arguments,
//! and `deferred` retries lookups and projections that need more evidence. Finalization resolves the
//! live variables before moving the expression and binding facts into `BodyFacts`.

use std::{collections::VecDeque, mem};

use anyhow::Context as _;
use rg_def_map::DefMapSource;
use rg_ir_model::{BodyRef, ExprId, identity::DeclarationRef};
use rg_semantic_ir::{ItemLookupQuery, SemanticItemSource};
use rg_source::ReadError;
use rg_ty::solver::{InferenceTable, SemanticDeclarations, SolverInterner, Ty};

use crate::{
    BodyData, BodyFacts,
    body::{ExprKind, facts::BodyResolution},
    resolution::BodyResolutionContext,
};

mod builtin_macro;
mod call;
mod closure;
mod deferred;
mod expr;
mod pat;
mod state;

use self::{deferred::Deferred, expr::BreakTarget, state::InferenceState};

pub(crate) struct InferenceContext<'query, D, I> {
    context: BodyResolutionContext<'query, D, I>,
    body: &'query BodyData,
}

impl<'query, D, I> InferenceContext<'query, D, I>
where
    D: DefMapSource + Copy,
    I: SemanticItemSource<'query> + Copy,
{
    pub(crate) fn new(
        def_maps: D,
        item_stores: I,
        item_lookup_query: &ItemLookupQuery<'query>,
        body_ref: BodyRef,
        body: &'query BodyData,
        cancellation: &rg_std::CancellationToken,
    ) -> Self {
        let context = BodyResolutionContext::new(
            def_maps,
            item_stores,
            body_ref,
            body,
            item_lookup_query,
            cancellation.clone(),
        );

        Self { context, body }
    }

    pub(crate) fn infer_body(self) -> anyhow::Result<BodyFacts> {
        self.with_inference(None, |inference| inference.infer_body())
    }

    /// Use the same expression walk as indexing and finalize just the argument's type.
    pub(crate) fn infer_argument_ty(
        context: BodyResolutionContext<'query, D, I>,
        argument: ExprId,
    ) -> anyhow::Result<rg_ty::Ty> {
        let body = context.body();
        Self { context, body }.with_inference(Some(argument), |mut inference| {
            inference.infer_expressions()?;
            rg_std::check_cancel!(inference.context, "read inferred argument type");
            // With no value in the slot, its expectation can still be in the
            // coercion queue after the surrounding call has settled.
            let state = inference.finish_coercions();
            Ok(state.table().finalize(state.expr_ty(argument)))
        })
    }

    fn with_inference<R>(
        self,
        argument_hole: Option<ExprId>,
        run: impl for<'s> FnOnce(BodyInference<'s, 'query, D, I>) -> anyhow::Result<R>,
    ) -> anyhow::Result<R> {
        let ty_context = self.context.ty_context();
        let declarations = SemanticDeclarations::new(&ty_context, &self.context);
        declarations
            .with_solver(|solver| {
                let cx = solver.interner();
                let env = cx.parameter_environment(self.body.owner().generic_def().into());
                run(BodyInference {
                    context: self.context.clone(),
                    body: self.body,
                    inference: InferenceState::new(
                        self.body.exprs().len(),
                        self.body.bindings().len(),
                        InferenceTable::new(solver, env),
                    ),
                    cx,
                    deferred: VecDeque::new(),
                    method_calls: Vec::new(),
                    break_targets: Vec::new(),
                    diverging_outputs: Vec::new(),
                    return_target: ReturnTarget {
                        expected: cx.unknown(),
                        values: None,
                    },
                    inference_exhausted: false,
                    depth: 0,
                    argument_hole,
                })
            })
            .context("read solver declarations")?
    }
}

struct ReturnTarget<'s> {
    expected: Ty<'s>,
    // Async expressions merge explicit returns with fallthrough before choosing a fallback.
    // Functions and ordinary closures coerce returns to their signature's output directly.
    values: Option<Vec<Ty<'s>>>,
}

/// One body's recursive inference operation. Structure and semantic query inputs are immutable;
/// live types, selected calls, and pending work are owned until the final body facts are published.
struct BodyInference<'s, 'query, D, I> {
    context: BodyResolutionContext<'query, D, I>,
    body: &'query BodyData,
    inference: InferenceState<'s>,
    cx: SolverInterner<'s>,
    deferred: VecDeque<Deferred<'s>>,
    // Navigation candidates are collected after receiver types have had the whole body to settle.
    method_calls: Vec<ExprId>,
    break_targets: Vec<BreakTarget<'s, 'query>>,
    diverging_outputs: Vec<Ty<'s>>,
    return_target: ReturnTarget<'s>,
    inference_exhausted: bool,
    depth: usize,
    argument_hole: Option<ExprId>,
}

impl<'s, 'query, D, I> BodyInference<'s, 'query, D, I>
where
    D: DefMapSource + Copy,
    I: SemanticItemSource<'query> + Copy,
{
    fn lower(&self, ty: &rg_ty::Ty) -> Ty<'s> {
        self.inference
            .table()
            .lower(ty, self.body.owner().generic_def().into())
    }

    /// A nested body owns its explicit returns. Restore the enclosing target on error too.
    fn with_return_target<R>(
        &mut self,
        target: ReturnTarget<'s>,
        infer: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let outer = mem::replace(&mut self.return_target, target);
        let result = infer(self);
        self.return_target = outer;
        result
    }

    /// Infer the body once, finish pending semantic work, then publish durable facts.
    #[rg_std::cancelable("start body inference", token = self.context)]
    pub(crate) fn infer_body(mut self) -> anyhow::Result<BodyFacts> {
        self.infer_expressions()?;
        self.resolve_method_declarations()
            .context("resolve method declarations")?;

        if self.inference_exhausted {
            tracing::warn!(body = ?self.context.body_ref(), "body inference stopped at a work limit; publishing partial results");
        }

        // A cancelled solver may return a conservative answer. Do not publish that answer as a
        // completed body.
        rg_std::check_cancel!(self.context, "finalize body facts");
        let initializer = self.context.evaluate_initializer()?;
        Ok(self.finish_coercions().finish(initializer))
    }

    fn infer_expressions(&mut self) -> anyhow::Result<()> {
        // Make declaration types available before visiting any parameter uses or return values.
        self.infer_parameters()
            .context("infer function parameters")?;
        let expected = self.return_target.expected;
        self.infer_expr(self.body.root_expr(), &expected)
            .context("infer root expression")?;
        let reads = self.body.macro_reads();
        if !reads.is_empty() {
            // These expressions share the body's binding types. A return in a read
            // is independent of the return type of the function being analyzed.
            let unknown = self.cx.unknown();
            self.with_return_target(
                ReturnTarget {
                    expected: unknown,
                    values: None,
                },
                |inference| -> anyhow::Result<()> {
                    for &read in reads {
                        inference
                            .infer_expr(read, &unknown)
                            .context("infer macro input")?;
                    }
                    Ok(())
                },
            )?;
        }
        // The last subtree may have supplied evidence for earlier operations. Complete those
        // before choosing the declarations that editor queries will see.
        self.fulfill_pending().context("complete body inference")?;
        // Keep unsuffixed numbers open while other evidence is available. Choosing i32/f64 can
        // itself unlock an impl, so give pending work another chance after applying the defaults.
        self.inference.table().fallback_numeric();
        self.fulfill_pending()
            .context("complete inference after numeric fallback")?;
        // A diverging coroutine's output can be any type. Give its consumers the first chance
        // to constrain it. Settling one await can reveal that an enclosing coroutine diverges too.
        while !self.diverging_outputs.is_empty() {
            for output in mem::take(&mut self.diverging_outputs) {
                if self.inference.root_resolved_ty(&output).is_var() {
                    self.inference
                        .constrain_infer_tys(&output, &self.cx.never());
                }
            }
            self.fulfill_pending()
                .context("complete inference after async output fallback")?;
        }
        Ok(())
    }

    /// Populate editor-facing declarations after inference settles. A uniquely selected call
    /// keeps its target; otherwise navigation can retain the broader lookup candidates.
    fn resolve_method_declarations(&mut self) -> Result<(), ReadError> {
        for call in mem::take(&mut self.method_calls) {
            rg_std::check_cancel!(self.context, "method declaration resolution");
            let ExprKind::MethodCall { receiver, .. } = self.body.expr_unchecked(call).kind else {
                continue;
            };

            // Repeating lookup for a selected call could disagree with the target whose
            // signature and substitutions already determined the inferred types.
            let resolution = if let Some(function) = self.inference.selected_call_function(call) {
                BodyResolution::Declarations([DeclarationRef::from(function)].into_iter().collect())
            } else if let Some(receiver) = receiver {
                let receiver_ty = self.inference.root_resolved_expr_ty(receiver);
                let targets = self.context.live().method_targets(
                    call,
                    receiver_ty,
                    self.inference.table(),
                )?;
                if targets.is_empty() {
                    BodyResolution::Unknown
                } else {
                    BodyResolution::Declarations(
                        targets
                            .into_iter()
                            .map(|t| DeclarationRef::from(t.function))
                            .collect(),
                    )
                }
            } else {
                BodyResolution::Unknown
            };
            self.inference.set_expr_resolution(call, resolution);
        }
        Ok(())
    }

    #[cfg(test)]
    fn before_expression(&self) {
        tests::before_expression(self.context.ty_context().cancellation());
    }
}

#[cfg(test)]
mod tests;
