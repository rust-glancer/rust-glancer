//! A pattern introduces captures at the current repetition depth. When a
//! template uses a capture we can tell exactly which loops should advance it.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context as _, Result};

use super::view::NodeKind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct MatcherGroup {
    pub(super) id: usize,
    pub(super) op: char,
}

pub(super) type Fields = BTreeMap<String, Vec<MatcherGroup>>;

/// An entry starting with a variable can match any head. A literal lets
/// `match opt.head` distinguish e.g. `one(x)` from `many(x, y)`.
#[derive(Clone)]
pub(crate) struct Record {
    pub(super) head: Option<String>,
    pub(super) fields: Fields,
}

#[derive(Clone)]
pub(crate) enum Shape {
    Tokens,
    Generics,
    Node(NodeKind),
    Record(Vec<Record>),
    List(Box<Shape>),
    Repeated(Vec<MatcherGroup>),
}

impl Shape {
    pub(super) fn element(self) -> Result<Self> {
        let Self::List(element) = self else {
            anyhow::bail!("expected a selection")
        };
        Ok(*element)
    }

    pub(super) fn require_tokens(&self) -> Result<()> {
        anyhow::ensure!(
            matches!(self, Self::Tokens | Self::Node(_)),
            "expected Rust tokens"
        );
        Ok(())
    }
}

/// A repetition can advance a capture directly, or a field of a particular
/// selected record. Two records from the same selector are independent.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Driver {
    pub(super) root: String,
    pub(super) field: Option<String>,
}

struct Repetition {
    op: char,
    group: Option<(usize, Option<String>)>,
    drivers: BTreeSet<Driver>,
}

#[derive(Default)]
pub(super) struct Scope {
    bindings: BTreeMap<String, (Shape, usize)>,
    repetitions: Vec<Repetition>,
    next_group: usize,
}

impl Scope {
    pub(super) fn bind_pattern(&mut self, fields: Fields) {
        // Different local patterns can both have a first group. Give each
        // pattern its own range, preserving pairing within that pattern.
        let base = self.next_group;
        for (name, mut path) in fields {
            for group in &mut path {
                group.id += base;
                self.next_group = self.next_group.max(group.id + 1);
            }
            let shape = if path.is_empty() {
                Shape::Tokens
            } else {
                Shape::Repeated(path)
            };
            self.bind(&name, shape);
        }
    }

    pub(super) fn bind(&mut self, name: &str, shape: Shape) {
        self.bindings
            .insert(name.to_owned(), (shape, self.repetitions.len()));
    }

    /// A selection, guard or match arm can use surrounding captures. Local
    /// bindings disappear afterwards, even if a name shadowed an outer one.
    pub(super) fn local<T>(&mut self, check: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        let outer = self.bindings.clone();
        let result = check(self);
        self.bindings = outer;
        result
    }

    pub(super) fn repeat(
        &mut self,
        op: char,
        check: impl FnOnce(&mut Self) -> Result<()>,
    ) -> Result<Vec<Driver>> {
        self.repetitions.push(Repetition {
            op,
            group: None,
            drivers: BTreeSet::new(),
        });
        check(self)?;
        let repetition = self.repetitions.pop().expect("opened repetition");
        anyhow::ensure!(
            !repetition.drivers.is_empty(),
            "repetition needs a repeated capture"
        );
        Ok(repetition.drivers.into_iter().collect())
    }

    pub(super) fn index(&self, depth: usize) -> Result<()> {
        anyhow::ensure!(
            depth < self.repetitions.len(),
            "invalid repetition index depth {depth}"
        );
        Ok(())
    }

    pub(super) fn resolve(&mut self, name: &str, count: Option<usize>) -> Result<Shape> {
        let (shape, base) = self
            .bindings
            .get(name)
            .with_context(|| format!("unknown expander binding {name}"))?;
        if let Shape::Repeated(path) = shape {
            let mut levels = path.len();
            if let Some(depth) = count {
                levels = self.repetitions.len() - base;
                anyhow::ensure!(
                    depth < path.len().saturating_sub(levels),
                    "invalid count depth for {name}"
                );
            }
            Self::drive(&mut self.repetitions[*base..], name, None, &path[..levels])?;
            return Ok(Shape::Tokens);
        }
        anyhow::ensure!(count.is_none(), "count requires a repeated capture {name}");
        Ok(shape.clone())
    }

    pub(super) fn narrow_head(&mut self, root: &str, literal: &str) {
        if let Some((Shape::Record(alternatives), _)) = self.bindings.get_mut(root) {
            alternatives.retain(|record| record.head.as_deref().is_none_or(|h| h == literal));
        }
    }

    pub(super) fn field(&mut self, root: &str, name: &str, alternatives: &[Record]) -> Result<()> {
        // A rule can always read the common head of alternatives. Only a
        // projection of the differing field needs a consistent group path.
        let mut paths = alternatives
            .iter()
            .filter_map(|record| record.fields.get(name));
        let path = paths
            .next()
            .with_context(|| format!("unknown match capture {root}.{name}"))?;
        anyhow::ensure!(
            paths.all(|p| p == path),
            "incompatible entry field {root}.{name}"
        );
        let base = self.bindings[root].1;
        Self::drive(&mut self.repetitions[base..], root, Some(name), path)
    }

    fn drive(
        repetitions: &mut [Repetition],
        name: &str,
        field: Option<&str>,
        path: &[MatcherGroup],
    ) -> Result<()> {
        anyhow::ensure!(
            path.len() <= repetitions.len(),
            "capture {name} needs {} repetition levels",
            path.len()
        );
        for (group, repetition) in path.iter().zip(repetitions) {
            let key = (group.id, field.map(|_| name.to_owned()));
            anyhow::ensure!(
                *repetition.group.get_or_insert_with(|| key.clone()) == key,
                "capture {name} belongs to a different matcher repetition"
            );
            anyhow::ensure!(
                group.op == repetition.op,
                "capture {name} requires the {} repetition operator",
                group.op
            );
            repetition.drivers.insert(Driver {
                root: name.to_owned(),
                field: field.map(str::to_owned),
            });
        }
        Ok(())
    }
}
