//! Work shared by expander rules and ordinary macros reached from expander output.
//! Inspect flat tokens before parsing them, including repeated copies of a long literal.

use rg_tt::{TopSubtree, tt::Leaf};

pub(crate) const MAX_WORK: usize = 65_536;
pub const MAX_DESCENDANT_CALLS: usize = 256;
pub const MAX_TOKENS: usize = 16_384;
pub const MAX_DEPTH: usize = 48;
pub const MAX_BYTES: usize = 128 * 1024;

/// A long literal copied many times can exceed the byte limit even in a short token tree.
pub fn within_limits(tree: &TopSubtree) -> bool {
    let tokens = tree.view().token_trees();
    if tokens.len() > MAX_TOKENS {
        return false;
    }
    let mut bytes = 0;
    let mut ends = Vec::new();
    for (index, token) in tokens.iter_flat_tokens().enumerate() {
        while ends.last().is_some_and(|end| *end <= index) {
            ends.pop();
        }
        if let rg_tt::tt::TokenTree::Subtree(subtree) = &token {
            if ends.len() >= MAX_DEPTH {
                return false;
            }
            ends.push(index + 1 + subtree.usize_len());
        }
        bytes += match token {
            rg_tt::tt::TokenTree::Leaf(Leaf::Ident(name)) => name.sym.as_str().len() + 3,
            rg_tt::tt::TokenTree::Leaf(Leaf::Literal(lit)) => {
                lit.text().len()
                    + lit.suffix().len()
                    + match lit.kind {
                        rg_tt::tt::LitKind::StrRaw(n)
                        | rg_tt::tt::LitKind::ByteStrRaw(n)
                        | rg_tt::tt::LitKind::CStrRaw(n) => 2 * usize::from(n),
                        _ => 0,
                    }
                    + 6
            }
            _ => 2,
        };
        if bytes > MAX_BYTES {
            return false;
        }
    }
    true
}
