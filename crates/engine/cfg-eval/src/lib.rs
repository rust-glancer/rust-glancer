//! Lowered cfg predicates and target-specific cfg evaluation.
//!
//! Syntax lowering, workspace metadata, macro expansion, and def-map collection all need to talk
//! about the same cfg language. This crate owns that small domain so those phases can share
//! predicates and options without routing through item-tree or def-map internals.

use rg_std::{MemoryRecorder, MemorySize, Shrink};
use rg_syntax::{
    SyntaxToken,
    ast::{self, HasAttrs},
};
use wincode::{SchemaRead, SchemaWrite};

/// Active cfg facts for one package under one Cargo target selection.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Shrink, SchemaRead, SchemaWrite)]
pub struct CfgOptions {
    atoms: Vec<String>,
    key_values: Vec<CfgKeyValue>,
}

impl CfgOptions {
    /// Builds cfg options for the host process when Cargo metadata is supplied without a target.
    pub fn current_host() -> Self {
        let mut options = Self::default();

        if cfg!(unix) {
            options.insert_atom("unix");
        }
        if cfg!(windows) {
            options.insert_atom("windows");
        }

        options.insert_key_value("target_arch", std::env::consts::ARCH);
        options.insert_key_value("target_os", std::env::consts::OS);
        options.insert_key_value("target_family", std::env::consts::FAMILY);
        options.insert_key_value("target_pointer_width", usize::BITS.to_string());

        #[cfg(target_env = "gnu")]
        options.insert_key_value("target_env", "gnu");
        #[cfg(target_env = "msvc")]
        options.insert_key_value("target_env", "msvc");
        #[cfg(target_env = "musl")]
        options.insert_key_value("target_env", "musl");
        #[cfg(target_env = "")]
        options.insert_key_value("target_env", "");

        #[cfg(target_vendor = "apple")]
        options.insert_key_value("target_vendor", "apple");
        #[cfg(target_vendor = "pc")]
        options.insert_key_value("target_vendor", "pc");
        #[cfg(target_vendor = "unknown")]
        options.insert_key_value("target_vendor", "unknown");

        options
    }

    /// Parses the line-oriented output of `rustc --print cfg`.
    pub fn from_rustc_cfg_output(output: &str) -> Self {
        let mut options = Self::default();

        for line in output
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
        {
            if let Some((key, value)) = line.split_once('=') {
                options.insert_key_value(key, Self::cfg_value_from_rustc(value));
            } else {
                options.insert_atom(line);
            }
        }

        options
    }

    pub fn insert_atom(&mut self, atom: impl Into<String>) {
        let atom = atom.into();
        if !self.atoms.contains(&atom) {
            self.atoms.push(atom);
        }
    }

    pub fn remove_atom(&mut self, atom: &str) {
        self.atoms.retain(|known| known != atom);
    }

    pub fn insert_key_value(&mut self, key: impl Into<String>, value: impl Into<String>) {
        let key_value = CfgKeyValue {
            key: key.into(),
            value: value.into(),
        };
        if !self.key_values.contains(&key_value) {
            self.key_values.push(key_value);
        }
    }

    pub fn contains_atom(&self, atom: &str) -> bool {
        self.atoms.iter().any(|known| known == atom)
    }

    pub fn contains_key_value(&self, key: &str, value: &str) -> bool {
        self.key_values
            .iter()
            .any(|known| known.key == key && known.value == value)
    }

    pub fn atoms(&self) -> &[String] {
        &self.atoms
    }

    pub fn key_values(&self) -> &[CfgKeyValue] {
        &self.key_values
    }

    fn cfg_value_from_rustc(value: &str) -> String {
        value
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'))
            .unwrap_or(value)
            .to_string()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Shrink, SchemaRead, SchemaWrite)]
pub struct CfgKeyValue {
    key: String,
    value: String,
}

impl CfgKeyValue {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn value(&self) -> &str {
        &self.value
    }
}

/// How an attribute reader treats `#[unsafe(...)]` while walking outer attributes.
#[derive(Clone, Copy)]
pub enum UnsafeAttrHandling {
    Keep,
    Unwrap,
}

/// Visit outer attributes in written order with the conditions that guard them.
/// For `cfg_attr(a, cfg_attr(b, derive(Clone)))`, `derive(Clone)` is guarded by `all(a, b)`.
pub fn visit_guarded_outer_metas(
    syntax: &(impl HasAttrs + ?Sized),
    unsafe_attrs: UnsafeAttrHandling,
    visit: impl FnMut(ast::Meta, Option<CfgPredicate>),
) {
    visit_guarded_metas(
        syntax.attrs().filter(|attr| attr.kind().is_outer()),
        unsafe_attrs,
        visit,
    );
}

fn visit_guarded_metas(
    attrs: impl Iterator<Item = ast::Attr>,
    unsafe_attrs: UnsafeAttrHandling,
    mut visit: impl FnMut(ast::Meta, Option<CfgPredicate>),
) {
    fn visit_meta(
        meta: ast::Meta,
        predicate: Option<CfgPredicate>,
        unsafe_attrs: UnsafeAttrHandling,
        visit: &mut impl FnMut(ast::Meta, Option<CfgPredicate>),
    ) {
        match meta {
            ast::Meta::CfgAttrMeta(meta) => {
                let nested_predicate = meta
                    .cfg_predicate()
                    .map(CfgPredicate::from_ast)
                    .unwrap_or(CfgPredicate::Invalid);
                let predicate = match predicate {
                    Some(parent) => CfgPredicate::All(vec![parent, nested_predicate]),
                    None => nested_predicate,
                };
                for nested in meta.metas() {
                    visit_meta(nested, Some(predicate.clone()), unsafe_attrs, visit);
                }
            }
            ast::Meta::UnsafeMeta(meta) if matches!(unsafe_attrs, UnsafeAttrHandling::Unwrap) => {
                if let Some(meta) = meta.meta() {
                    visit_meta(meta, predicate, unsafe_attrs, visit);
                }
            }
            meta => visit(meta, predicate),
        }
    }

    for attr in attrs {
        if let Some(meta) = attr.meta() {
            visit_meta(meta, None, unsafe_attrs, &mut visit);
        }
    }
}

/// Cfg gates that target-specific phases evaluate for attr-bearing syntax.
#[derive(Debug, Clone, PartialEq, Eq, Default, SchemaRead, SchemaWrite, Shrink)]
pub struct CfgExpr {
    pub gates: Vec<CfgGate>,
}

impl CfgExpr {
    /// Extracts only the outer cfg attributes that decide whether syntax is active.
    pub fn from_attrs(syntax: &impl HasAttrs) -> Self {
        Self::from_attr_iter(syntax.attrs().filter(|attr| attr.kind().is_outer()))
    }

    /// A module can disable its contents with an inner `#![cfg(...)]` as well.
    /// For a separate module file, check both its declaration and the file itself.
    pub fn from_module_attrs(syntax: &impl HasAttrs) -> Self {
        Self::from_attr_iter(ast::attrs_including_inner(syntax))
    }

    fn from_attr_iter(attrs: impl Iterator<Item = ast::Attr>) -> Self {
        let mut expr = Self::default();

        visit_guarded_metas(attrs, UnsafeAttrHandling::Keep, |meta, guard| {
            let ast::Meta::CfgMeta(meta) = meta else {
                return;
            };
            let cfg = meta
                .cfg_predicate()
                .map(CfgPredicate::from_ast)
                .unwrap_or(CfgPredicate::Invalid);
            expr.gates.push(match guard {
                Some(predicate) => CfgGate::CfgAttr { predicate, cfg },
                None => CfgGate::Direct(cfg),
            });
        });

        expr
    }
}

/// One top-level gate that can make attr-bearing syntax inactive.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, Shrink)]
pub enum CfgGate {
    /// A condition that must hold, such as an item's `#[cfg(...)]` or a module's `#![cfg(...)]`.
    Direct(CfgPredicate),
    /// A `cfg` attribute enabled only when its enclosing `cfg_attr` conditions all hold.
    CfgAttr {
        predicate: CfgPredicate,
        cfg: CfgPredicate,
    },
}

impl MemorySize for CfgGate {
    fn record_memory_children(&self, recorder: &mut MemoryRecorder) {
        match self {
            Self::Direct(predicate) => predicate.record_memory_children(recorder),
            Self::CfgAttr { predicate, cfg } => {
                recorder.scope("predicate", |recorder| {
                    predicate.record_memory_children(recorder);
                });
                recorder.scope("cfg", |recorder| cfg.record_memory_children(recorder));
            }
        }
    }
}

/// Lowered cfg predicate syntax used by target-specific evaluators.
#[derive(Debug, Clone, PartialEq, Eq, SchemaRead, SchemaWrite, Shrink)]
pub enum CfgPredicate {
    True,
    False,
    Atom(String),
    KeyValue { key: String, value: String },
    All(Vec<CfgPredicate>),
    Any(Vec<CfgPredicate>),
    Not(Vec<CfgPredicate>),
    Invalid,
}

impl CfgPredicate {
    /// Lowers parsed cfg syntax into a stable, AST-independent predicate tree.
    pub fn from_ast(predicate: ast::CfgPredicate) -> Self {
        match predicate {
            ast::CfgPredicate::CfgAtom(atom) => Self::from_atom(atom),
            ast::CfgPredicate::CfgComposite(composite) => Self::from_composite(composite),
        }
    }

    fn from_atom(atom: ast::CfgAtom) -> Self {
        if atom.true_token().is_some() {
            return Self::True;
        }
        if atom.false_token().is_some() {
            return Self::False;
        }

        let Some(key) = atom.ident_token().map(|token| token.text().to_string()) else {
            return Self::Invalid;
        };

        if atom.eq_token().is_some() {
            return match atom.string_token().and_then(Self::string_token_value) {
                Some(value) => Self::KeyValue { key, value },
                None => Self::Invalid,
            };
        }

        Self::Atom(key)
    }

    fn from_composite(composite: ast::CfgComposite) -> Self {
        let predicates = composite
            .cfg_predicates()
            .map(Self::from_ast)
            .collect::<Vec<_>>();
        match composite.keyword().as_ref().map(SyntaxToken::text) {
            Some("all") => Self::All(predicates),
            Some("any") => Self::Any(predicates),
            Some("not") => Self::Not(predicates),
            _ => Self::Invalid,
        }
    }

    fn string_token_value(token: SyntaxToken) -> Option<String> {
        let text = token.text();
        if let Some(value) = text
            .strip_prefix('"')
            .and_then(|text| text.strip_suffix('"'))
        {
            return Some(value.to_string());
        }

        // Error-tolerant syntax can preserve surrounding token trivia. Pull out the quoted payload if
        // the token still contains a recognizable string literal.
        let first_quote = text.find('"')?;
        let last_quote = text.rfind('"')?;
        (first_quote < last_quote).then(|| text[first_quote + 1..last_quote].to_string())
    }
}

impl MemorySize for CfgPredicate {
    fn record_memory_children(&self, recorder: &mut MemoryRecorder) {
        match self {
            Self::Atom(atom) => atom.record_memory_children(recorder),
            Self::KeyValue { key, value } => {
                recorder.scope("key", |recorder| key.record_memory_children(recorder));
                recorder.scope("value", |recorder| value.record_memory_children(recorder));
            }
            Self::All(predicates) | Self::Any(predicates) | Self::Not(predicates) => {
                predicates.record_memory_children(recorder);
            }
            Self::True | Self::False | Self::Invalid => {}
        }
    }
}

/// Target-specific cfg environment used while collecting real definitions.
#[derive(Clone, Copy)]
pub struct CfgEvaluator<'a> {
    options: &'a CfgOptions,
    target_test_enabled: bool,
}

impl<'a> CfgEvaluator<'a> {
    /// Creates an evaluator for one target's cfg options.
    ///
    /// `#[cfg(test)]` is not reported by rustc target cfg output; Cargo enables it for test and
    /// bench targets, so the target-owning phase passes that bit explicitly.
    pub fn new(options: &'a CfgOptions, target_test_enabled: bool) -> Self {
        Self {
            options,
            target_test_enabled,
        }
    }

    /// Flatten nested cfg_attr in written order. A missing predicate contributes no
    /// attributes. Return the number visited so callers with a work budget can charge it.
    pub fn collect_active_metas(
        cfg: Option<Self>,
        meta: ast::Meta,
        out: &mut Vec<ast::Meta>,
    ) -> usize {
        let ast::Meta::CfgAttrMeta(conditional) = meta else {
            out.push(meta);
            return 1;
        };
        let mut visited = 1;
        if let Some(cfg) = cfg
            && conditional
                .cfg_predicate()
                .is_some_and(|p| cfg.is_predicate_enabled(&CfgPredicate::from_ast(p)))
        {
            for meta in conditional.metas() {
                visited += Self::collect_active_metas(Some(cfg), meta, out);
            }
        }
        visited
    }

    /// Returns whether all gates admit the syntax for this target.
    pub fn is_enabled(&self, cfg: &CfgExpr) -> bool {
        cfg.gates.iter().all(|gate| self.evaluate_gate(gate))
    }

    /// Returns whether outer cfg attributes admit this syntax node for this target.
    pub fn is_syntax_enabled(&self, syntax: &impl HasAttrs) -> bool {
        self.is_enabled(&CfgExpr::from_attrs(syntax))
    }

    pub fn is_module_enabled(&self, syntax: &impl HasAttrs) -> bool {
        self.is_enabled(&CfgExpr::from_module_attrs(syntax))
    }

    /// Expand cfg_attr on a declaration, including attributes inside a module.
    pub fn active_metas(&self, attributes: impl Iterator<Item = ast::Attr>) -> Vec<ast::Meta> {
        let mut attrs = Vec::new();
        for meta in attributes.filter_map(|attr| attr.meta()) {
            Self::collect_active_metas(Some(*self), meta, &mut attrs);
        }
        attrs
    }

    /// Keeps an attr-bearing syntax node only when it is active for this target.
    pub fn enabled_syntax<T: HasAttrs>(&self, syntax: T) -> Option<T> {
        self.is_syntax_enabled(&syntax).then_some(syntax)
    }

    fn evaluate_gate(&self, gate: &CfgGate) -> bool {
        match gate {
            CfgGate::Direct(predicate) => self.evaluate_predicate(predicate),
            CfgGate::CfgAttr { predicate, cfg } => {
                // `cfg_attr(p, cfg(q))` only contributes the nested cfg when `p` is active.
                !self.evaluate_predicate(predicate) || self.evaluate_predicate(cfg)
            }
        }
    }

    pub fn is_predicate_enabled(&self, predicate: &CfgPredicate) -> bool {
        self.evaluate_predicate(predicate)
    }

    fn evaluate_predicate(&self, predicate: &CfgPredicate) -> bool {
        match predicate {
            CfgPredicate::True => true,
            CfgPredicate::False => false,
            CfgPredicate::Atom(atom) => self.evaluate_atom(atom),
            CfgPredicate::KeyValue { key, value } => self.options.contains_key_value(key, value),
            CfgPredicate::All(predicates) => predicates
                .iter()
                .all(|predicate| self.evaluate_predicate(predicate)),
            CfgPredicate::Any(predicates) => predicates
                .iter()
                .any(|predicate| self.evaluate_predicate(predicate)),
            CfgPredicate::Not(predicates) => match predicates.as_slice() {
                [predicate] => !self.evaluate_predicate(predicate),
                _ => true,
            },
            // Invalid or unsupported cfg syntax is treated as enabled to avoid hiding real code
            // because our parser did not understand an edge case.
            CfgPredicate::Invalid => true,
        }
    }

    fn evaluate_atom(&self, atom: &str) -> bool {
        if atom == "test" {
            return self.target_test_enabled || self.options.contains_atom("test");
        }

        self.options.contains_atom(atom)
    }
}

rg_std::memsize::impl_memory_size_children! {
    CfgOptions => atoms, key_values;
    CfgKeyValue => key, value;
    CfgExpr => gates;
}

#[cfg(test)]
mod tests {
    use super::{CfgEvaluator, CfgOptions, CfgPredicate};

    #[test]
    fn parses_rustc_cfg_output() {
        let options = CfgOptions::from_rustc_cfg_output(
            r#"
            unix
            target_arch="x86_64"
            feature="std"
            "#,
        );

        assert!(options.contains_atom("unix"));
        assert!(options.contains_key_value("target_arch", "x86_64"));
        assert!(options.contains_key_value("feature", "std"));
    }

    #[test]
    fn evaluates_predicates_against_options_and_test_bit() {
        let mut options = CfgOptions::default();
        options.insert_atom("unix");
        options.insert_key_value("feature", "std");

        let cfg = CfgEvaluator::new(&options, false);
        assert!(cfg.is_predicate_enabled(&CfgPredicate::All(vec![
            CfgPredicate::Atom("unix".to_string()),
            CfgPredicate::KeyValue {
                key: "feature".to_string(),
                value: "std".to_string(),
            },
        ])));
        assert!(!cfg.is_predicate_enabled(&CfgPredicate::Atom("test".to_string())));

        let test_cfg = CfgEvaluator::new(&options, true);
        assert!(test_cfg.is_predicate_enabled(&CfgPredicate::Atom("test".to_string())));

        let mut explicit_options = CfgOptions::default();
        explicit_options.insert_atom("test");
        let explicit_cfg = CfgEvaluator::new(&explicit_options, false);
        assert!(explicit_cfg.is_predicate_enabled(&CfgPredicate::Atom("test".to_string())));
    }
}
