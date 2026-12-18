//! Built-ins inspect the written Rust and project files. The expander owns
//! the conversion between their generated tokens and the caller's syntax.

use std::{path::Path, sync::Arc};

use proc_macro2::TokenStream;
use rg_builtin_proc_macros::{BuiltinError, BuiltinProcMacro};
use rg_macro_expand::{ExpansionParseKind, ExpansionSyntax, expander_limits::within_limits};
use rg_tt::{Span, TokenOrigins, TopSubtree};

use crate::{ExpanderOutput, tokens};

pub fn expand_derive(
    builtin: BuiltinProcMacro,
    owner: &TopSubtree,
    site: Span,
    package_root: &Path,
    read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
) -> Result<ExpansionSyntax, BuiltinError> {
    let owner = owner.view().token_trees().to_string();
    let output = builtin.expand_derive(&owner, package_root, read)?;
    parse(output, site, ExpansionParseKind::Items)
}

pub fn expand_body(
    builtin: BuiltinProcMacro,
    args: &TopSubtree,
    site: Span,
    position: ExpansionParseKind,
    package_root: &Path,
    workspace_root: &Path,
    read: impl FnMut(&Path) -> anyhow::Result<Option<Arc<str>>>,
) -> Result<ExpansionSyntax, BuiltinError> {
    if !matches!(
        position,
        ExpansionParseKind::Expr | ExpansionParseKind::Statements
    ) {
        return Err(BuiltinError::Unsupported);
    }
    if !within_limits(args) {
        return Err(BuiltinError::LimitReached);
    }
    let args = args.view().token_trees().to_string();
    let output = builtin.expand_body(&args, package_root, workspace_root, read)?;
    parse(output, site, position)
}

fn parse(
    output: TokenStream,
    mut site: Span,
    position: ExpansionParseKind,
) -> Result<ExpansionSyntax, BuiltinError> {
    // A name from a grammar or a database column has no token in the call.
    // Use the call site for navigation without treating it as a copied name.
    site.origins = TokenOrigins::synthetic(site.origins.first());
    let tokens = tokens::token_tree(output, site).map_err(|_| BuiltinError::LimitReached)?;
    if !within_limits(&tokens) {
        return Err(BuiltinError::LimitReached);
    }
    ExpanderOutput::parse_tokens(tokens, position).map_err(|_| BuiltinError::Unsupported)
}
