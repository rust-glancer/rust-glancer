//! Attribute and derive inputs that need the annotated declaration.

use rg_ir_model::{DefMapRef, ModuleRef, ProcMacroKind};
use rg_proc_macro_expander::{ExpanderInputRead, ExpanderInputReadKind, ExpanderNote};
use rg_syntax::ast;
use rg_tt::TopSubtree;
use wincode::{SchemaRead, SchemaWrite};

use super::{calls::ResolvedCall, owner::OwnerSyntax};
use crate::{
    ExpanderReadTarget,
    build::macros::expander_inputs::{InputReadResolver, ItemMacroInputs},
    source::expander_read::{ExpanderBodyExpression, ExpanderOrigin},
};

#[derive(Clone, Default, PartialEq, Eq, SchemaRead, SchemaWrite)]
pub(super) struct AnnotatedItemInputs {
    pub(super) written: ItemMacroInputs,
    pub(super) expressions: Vec<ExpanderBodyExpression>,
}

impl AnnotatedItemInputs {
    /// Record module-scope reads now and keep expression tokens that need the written body.
    /// For example, `#[input(initialize = Input::load)]` can resolve in the module, while
    /// `#[instrument(fields(user = request.user))]` needs the function's parameters.
    pub(super) fn record_expansion(
        &mut self,
        owner: &OwnerSyntax<'_>,
        module: ModuleRef,
        call: &ResolvedCall,
        keeps_owner: bool,
        notes: Vec<ExpanderNote>,
        roles: Vec<ExpanderInputRead>,
    ) {
        let resolver = InputReadResolver {
            module,
            file: owner.file,
            generics: owner.item.generic_param_list(),
            // Module lookup cannot identify a type declared inside a function.
            derive_owner: (call.rule.kind == ProcMacroKind::Derive
                && matches!(module.origin, DefMapRef::Crate(_)))
            .then_some(&owner.item),
            input_token: &|token| owner.input_token(token),
        };
        resolver.record_notes(call.def_ref, notes, &mut self.written);
        let keeps_function = keeps_owner && matches!(owner.item, ast::Item::Fn(_));
        let body_expression = |tokens: TopSubtree| ExpanderBodyExpression {
            tokens: tokens.into(),
            site: call.site,
            defining_crate: call.dollar_crate,
        };
        for role in roles {
            match role.kind {
                ExpanderInputReadKind::Parameter => {
                    let Some((name, declaration)) = owner.parameter(&role.tokens) else {
                        continue;
                    };
                    // In `skip(request)`, verify that `request` names a written parameter first.
                    // A block-local function's parameters can only be found through its body.
                    if keeps_function && matches!(module.origin, DefMapRef::Body(_)) {
                        self.expressions.push(body_expression(role.tokens));
                    } else {
                        self.written.reads.push(resolver.read(
                            ExpanderOrigin::Token(name),
                            ExpanderReadTarget::Parameter {
                                declaration: ExpanderOrigin::Token(declaration),
                            },
                        ));
                    }
                }
                ExpanderInputReadKind::Expr if keeps_function => {
                    self.expressions.push(body_expression(role.tokens))
                }
                ExpanderInputReadKind::Expr
                | ExpanderInputReadKind::Type
                | ExpanderInputReadKind::WherePredicates
                | ExpanderInputReadKind::ModulePath
                | ExpanderInputReadKind::TypePath
                | ExpanderInputReadKind::ValuePath => resolver.record_read(role, &mut self.written),
            }
        }
    }
}
