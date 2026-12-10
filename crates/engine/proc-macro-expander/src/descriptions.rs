use rg_arena::Arena;
use rg_std::{MemorySize, Shrink};
use wincode::{SchemaRead, SchemaWrite};

rg_arena::arena_id!(
    /// A description slot shared by the names and Markdown tables of one bundle.
    #[derive(SchemaRead, SchemaWrite, MemorySize, Shrink)]
    #[memsize(leaf)]
    #[shrink(leaf)]
    pub ExpanderDescriptionId
);

pub(crate) type DescriptionNames = Arena<ExpanderDescriptionId, String>;

/// Markdown for a bundle's `note(...)` outputs. Hover reads it separately from the rule, so
/// changing the wording leaves expansions that already recorded the description ID reusable.
#[derive(Debug, PartialEq, Eq, SchemaRead, SchemaWrite, MemorySize)]
pub struct ExpanderDocumentation(pub(crate) Arena<ExpanderDescriptionId, String>);

impl ExpanderDocumentation {
    pub fn get(&self, id: ExpanderDescriptionId) -> Option<&str> {
        self.0.get(id).map(String::as_str)
    }
}
