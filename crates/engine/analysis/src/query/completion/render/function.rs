//! Shared function-completion rendering.
//!
//! Function and method completions need more than a label: they reuse signatures and documentation
//! for display, distinguish receiver methods from associated functions, and turn parameter names
//! into snippet placeholders when the client supports them. Existing call parentheses suppress a
//! second generated argument list. Written generic arguments also stay after the name.

use rg_ir_view::{
    display::{signature::SignatureRenderer, syntax::SyntaxRenderer},
    member::{MemberFunction, MemberView},
};

use super::{CallCompletionKind, escape_lsp_snippet_text};
use crate::{
    model::{
        CompletionApplicability, CompletionEdit, CompletionInsertText, CompletionItem,
        CompletionKind, CompletionLabelDetails, CompletionTarget,
    },
    query::completion::{
        CompletionContext,
        relevance::{CompletionSortPolicy, CompletionSortPriority},
    },
};

/// Inputs that vary between function completion sites.
pub(crate) struct FunctionCompletionRequest<'label, 'member> {
    pub(crate) function: MemberFunction<'member>,
    pub(crate) label_override: Option<&'label str>,
    pub(crate) kind: CompletionKind,
    pub(crate) applicability: CompletionApplicability,
    pub(crate) edit: CompletionEdit,
    pub(crate) call_completion: CallCompletionKind,
    pub(crate) sort_policy: CompletionSortPolicy,
    pub(crate) sort_priority: Option<CompletionSortPriority>,
}

/// Applies shared display, documentation, and call-snippet policy to function candidates.
pub(crate) struct FunctionCompletionRenderer<'source> {
    query: CompletionContext<'source>,
    syntax: SyntaxRenderer,
}

impl<'source> FunctionCompletionRenderer<'source> {
    pub(crate) fn new(query: CompletionContext<'source>, syntax: SyntaxRenderer) -> Self {
        Self { query, syntax }
    }

    /// Builds display and snippet metadata for a resolved function declaration.
    pub(crate) fn completion(
        &self,
        members: &MemberView<'_, '_>,
        request: FunctionCompletionRequest<'_, '_>,
    ) -> anyhow::Result<CompletionItem> {
        let function = request.function;
        let label = request.label_override.unwrap_or_else(|| function.name());
        let label = self.syntax.identifier(label).to_string();
        let (insert_text, call_suffix) = if self.query.inserts_call(request.call_completion) {
            let skip_self = matches!(request.call_completion, CallCompletionKind::MethodCall);
            Self::call_snippet(&label, function, skip_self)
        } else {
            (CompletionInsertText::Plain, "")
        };

        // Keep the name itself unchanged. The editor uses it to filter completions and
        // we also need the original name when rechecking an import after an edit.
        let signatures = SignatureRenderer::new(self.syntax.edition());
        let label_details = if self.query.client_capabilities.label_details_support {
            Some(CompletionLabelDetails {
                call_suffix,
                trait_name: members
                    .declaring_trait_name(function.function_ref())?
                    .map(|name| self.syntax.identifier(name).to_string()),
                description: signatures.compact_function_signature(function),
            })
        } else {
            None
        };

        let target = CompletionTarget::Function(function.function_ref());
        Ok(CompletionItem {
            relevance: request.sort_policy.relevance(request.sort_priority),
            label,
            label_details,
            filter_text: None,
            kind: request.kind,
            target,
            applicability: request.applicability,
            detail: Some(signatures.member_function_signature(function)),
            documentation: function.docs_text(),
            insert_text,
            edit: Some(request.edit),
            import: None,
        })
    }

    /// Only show the ellipsis if the snippet actually inserts an argument. For instance,
    /// `value.read()` and `Reader::read(&value)` have different labels for the same method.
    fn call_snippet(
        label: &str,
        function: MemberFunction<'_>,
        skip_self: bool,
    ) -> (CompletionInsertText, &'static str) {
        let mut snippet = escape_lsp_snippet_text(label);
        snippet.push('(');
        let arguments = function
            .parameters()
            .skip(usize::from(skip_self && function.has_self_receiver()));
        let parens = if arguments.len() == 0 { "()" } else { "(…)" };
        for (idx, param) in arguments.enumerate() {
            if idx > 0 {
                snippet.push_str(", ");
            }
            let placeholder = param
                .simple_binding_name()
                .map_or_else(|| format!("arg{}", idx + 1), str::to_owned);
            snippet.push_str(&format!(
                "${{{}:{}}}",
                idx + 1,
                escape_lsp_snippet_text(&placeholder)
            ));
        }

        snippet.push(')');
        snippet.push_str("$0");
        (CompletionInsertText::Snippet(snippet), parens)
    }
}
