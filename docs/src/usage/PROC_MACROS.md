# Procedural macros

Rust Glancer analyzes procedural macros without running the macro crate. Instead, an
**expander** describes what the editor can learn from a call. Several exports can share
the same rule in a `.rge` file. A bundle groups the rules for a Cargo package, and a
registry indexes the bundles. Rust Glancer ships with a registry that works offline.

## What the editor can see

Consider a function annotated with `tracing::instrument`.

```rust,ignore
#[tracing::instrument(skip(request))]
fn handle(request: Request) {
    request.send();
}
```

The expander keeps the written function, tells the editor that `request` inside `skip(…)`
refers to the parameter, and supplies hover text on `skip`. Go to Definition can now
take you from the attribute to the parameter. Renaming the parameter can update the
attribute and the use in the body together.

Expanders can describe different parts of a macro independently.

- A derive can add declarations. For example, `thiserror::Error` can add a `From` impl
  for a variant with a `#[from]` field.
- An attribute can keep the original item, add items alongside it, replace it or remove it.
- A function-like macro can supply Rust syntax, just a result type, or only references
  inside its arguments. Completion in an argument can work even when the result type
  is unknown.

Navigation and rename need different information. For example, renaming `Order` to
`Purchase` can also update `OrderBuilder` when the rule adds a fixed suffix. If a
generated name combines several transformations, the editor may leave its uses
unchanged. Check the rename preview for such names.

## Macros that read other files

Sometimes the arguments of a macro don't tell us enough. Say, you have a
`#[derive(pest_derive::Parser)]` with `#[grammar = "syntax.pest"]`. What should
we suggest when you type `Rule::`?

We read the grammar and use the names of the rules as variants of `Rule`. We look
for `syntax.pest` in the package root first and then in `src`. Inline grammars work too.

For SQLx, we can get the fields of a query result from the offline data in `.sqlx`.
We look in the calling package first and then in the workspace root. The SQL has to
match exactly, including whitespace. We don't connect to your database.

This [built-in support](https://github.com/rust-glancer/rust-glancer/tree/main/crates/engine/builtin-proc-macros/src)
applies to selected versions of Pest and SQLx from crates.io. If you override or
disable the shipped rule, you also turn off the corresponding built-in support.

## Configuration

Shared settings go under `[proc-macros]` in `.rust-glancer/config.toml` at the Cargo workspace root.
The file is optional. Both the language server and `rust-glancer analyze` read it.

For example, to try a local bundle for one crate while keeping the shipped registry
for the rest, point `bundles` at the directory containing the bundle's manifest.

```toml
[proc-macros]
bundles = ["tools/expanders/my-macros"]
```

In VS Code, the setting is `rust-glancer.procMacros`. Other LSP clients can pass the same object
as `initializationOptions.procMacros`. Both the shared file and the editor accept these lists.

| Setting | Contents |
| --- | --- |
| `bundles` | Paths to directories containing a `bundle.toml` manifest. |
| `registries` | Paths to registry directories containing `index.toml` or to packed `.rgpack` files. |
| `disable` | Rules that turn off individual macro exports across all sources. |

In both the shared file and the editor settings, relative paths are resolved from the Cargo
workspace root. Absolute paths are also accepted. Each list supplied by the editor replaces the
corresponding shared list. An omitted list inherits the shared value. An explicit `[]` clears
that list.

Reindex the workspace to pick up changes to the shared file or local expander sources. Changes to
editor settings take effect after a language server restart.

## Expander selection

Selection uses the package that defines the macro. For example, the `instrument`
attribute imported through `tracing` is defined by `tracing-attributes`. Renaming
the import does not change which bundle applies. The package source and version,
enabled features and target configuration can affect which rules match.

For each macro export, Rust Glancer uses the first matching rule in this order.

1. Directly configured bundles.
2. Configured registries, in list order.
3. The registry shipped with Rust Glancer.

The direct bundles count as one source. If a source would supply two matching rules for the same
export, workspace indexing fails. The Rust Glancer binary must support the registry's index format
and the language version used by the selected expanders.

## Disabling an expander

In the shared file, each rule can be written as a `[[proc-macros.disable]]` table. In the editor,
each rule is an object in the `disable` list. All five fields are required and have string values.

| Field | Meaning |
| --- | --- |
| `package` | Cargo package that defines the macro, even when another crate re-exports it. |
| `source` | `crates-io`, the Cargo source string for a Git dependency or another registry, or `path:` followed by a package directory or `Cargo.toml` path. Relative `path:` values use the Cargo workspace root. |
| `version` | Cargo version requirement for the defining package. |
| `kind` | `attribute`, `derive`, `function`, or `function-like`. Both `function` and `function-like` match `name!(...)` macros. |
| `export` | Name under which the defining package exports the macro. |

For example, to disable the `instrument` expander for releases in the `0.1` series,
add this table to `.rust-glancer/config.toml` and reindex.

```toml
[[proc-macros.disable]]
package = "tracing-attributes"
source = "crates-io"
version = "0.1"
kind = "attribute"
export = "instrument"
```

## Registry commands

`rust-glancer registry check [DIRECTORY] [BUNDLES]...` validates registry bundles and runs the cases
in their `test_cases.toml` files. `DIRECTORY` defaults to the working directory. Bundle paths are
the paths listed in `index.toml`. If no bundle paths are given, the command checks the whole registry.

`rust-glancer registry pack <DIRECTORY> <DESTINATION>` validates the registry, writes a `.rgpack`
snapshot, and prints its SHA-256 checksum.

To write a rule, start with the registry's [expander guide](https://github.com/rust-glancer/proc-macro-registry/blob/main/docs/language.md)
and [test instructions](https://github.com/rust-glancer/proc-macro-registry/blob/main/docs/expanders.md).
The [language reference](https://github.com/rust-glancer/proc-macro-registry/blob/main/docs/language-reference.md)
lists captures, Rust properties, selections and reads. Check local bundles with the
same Rust Glancer build that you use in the editor.
