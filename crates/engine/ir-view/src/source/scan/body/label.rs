//! Request-local loop-label scope over indexed body expressions.
//!
//! Body IR stores a label on the expression that declares it, but it does not retain a separate
//! "jump targets visible at this offset" index. This scanner rebuilds that small view only for the
//! active request by looking at the written expressions that enclose the cursor.

use rg_body_ir::ExprKind;
use rg_source::ReadError;
use rg_std::UniqueVec;

use super::BodyCompletionScanner;

impl BodyCompletionScanner<'_, '_> {
    /// Finds the jump targets visible from one `break` or `continue` position.
    ///
    /// ```text
    /// 'outer: loop {
    ///     'inner: while ready() {
    ///         break '$0
    ///     }
    /// }
    /// ```
    ///
    /// The result is `["'inner", "'outer"]`: narrower source spans come first, and a shadowed label
    /// spelling appears only once.
    pub(crate) fn labels(&self) -> Result<Vec<String>, ReadError> {
        let mut labels = Vec::new();
        for (_, body) in self.bodies(None)? {
            for expr in body.exprs() {
                let source = body.source_at(expr.source);
                if !source.is_exact_in_file(self.file_id) || !source.span.touches(self.offset) {
                    continue;
                }
                let label = match &expr.kind {
                    ExprKind::Block { label, .. }
                    | ExprKind::Loop { label, .. }
                    | ExprKind::While { label, .. }
                    | ExprKind::For { label, .. } => label.as_ref(),
                    _ => None,
                };
                let Some(label) = label else {
                    continue;
                };
                labels.push((source.span.len(), label.name.to_string()));
            }
        }

        // The narrowest enclosing expression is the nearest jump target. Deduplicate names after
        // sorting so a shadowing inner label wins deterministically.
        labels.sort_by_key(|(source_len, _)| *source_len);
        let mut result = UniqueVec::new();
        for (_, label) in labels {
            result.push(label);
        }
        Ok(result.into_vec())
    }
}
