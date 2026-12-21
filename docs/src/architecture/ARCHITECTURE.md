# Architecture overview

This project implements an LSP server and extensions for VS Code and Zed.
The server supports multiple workspace folders, and at a high level it works as follows.

- The client talks to a single LSP server.
- The LSP server figures out which engine to talk to. There is one engine per "real"
  workspace, i.e. per Cargo workspace.
- An engine takes care of indexing its workspace and answering queries about it.

Say, you have a folder with 10 unrelated Rust projects in it, and you open this folder
in VS Code. We don't want to start 10 engines right away. So when you open a Rust file,
we [ask Cargo][owner] which workspace it belongs to. If we already have an engine for
this workspace, we use it. Otherwise we start one. We remember this decision until
you close the file.

It also works the other way around. If you open just the `src` directory of one of
the packages, we still try to find the enclosing Cargo workspace and
[watch it for changes][registry].

If you open a file outside of the workspace folders, we try to use the last active
engine. Typically you get there by following Go to Definition into a dependency
that this engine already knows about.

Each engine is spawned as a subprocess. Communication is implemented using `tarpc`.
The server can send [queries and notifications][service] to an engine, and an engine
can send notifications back, e.g. diagnostics or progress reports.

## Engine

There are two things we call a query in this project.

- Something the editor asks us, e.g. "what completions are available at this cursor?"
- Something we ask ourselves in order to answer the first question, e.g. "what are
  the types of the local variables in this function?"

For the latter we use [Ajika](https://github.com/rust-glancer/ajika). It remembers
the result of a query and what we had to read to compute it. So if you ask the same
question again, we can check whether the answer is still valid. And since Ajika can
store this information on the filesystem, "again" can be after you restart the editor.

### Indexing

When an engine starts, it [loads the workspace][initialize]. We call `cargo metadata`,
figure out which packages depend on which, and look for the standard library sources
and [build script outputs](../usage/TROUBLESHOOTING.md#build-scripts) left by Cargo.

Now we have enough information to build a [`Project`][builder]. What do we actually
want to know about the code at this point?

Consider this example.

```rust
pub struct User {
    pub email: String,
}

impl User {
    pub fn email(&self) -> &str {
        &self.email
    }
}

fn send_email(user: &User) {
    let address = user.email();
}
```

We'd like to know that there is a struct called `User`, an `impl` for it, and a function
called `send_email`. We can live quite happily without knowing what type `address` has
until you actually open this file and ask us about it.

So [indexing][initial] asks for the [declarations][target] of each Cargo target we
analyze. E.g. a package with a library and a binary can have two different sets of
declarations. If we need to compute them, roughly the following happens.

- We [parse][parse] Rust files and build an [item tree][items] for each file.
  This gives us things like function signatures, without trying to resolve what
  the names in these signatures refer to.
- We build a [DefMap][defmap]. Here we figure out which modules exist, resolve imports
  and expand macros. By the end of this step we know what names are available where.
- We build semantic IR for module-level items. E.g. now we can look up the fields
  of `User`. We also collect enough information about traits and impls to look up
  their members later.

These are dependencies between queries. Different targets can be processed in
parallel, and if we have a valid cached result we can skip work altogether.

There is a small trick with [associated items][members]. We can know that there's an
`impl User` without having to expand all the macros inside it and build declarations
for all its methods. That's a separate query per trait or impl. We do need some of
them during indexing, e.g. to find Rust's language items. The rest can wait.

Before we accept the result, we check that the [sources][source] we've read haven't
changed under our feet. The project keeps the workspace metadata and information
about which files belong to which targets. The declarations themselves can stay on
disk until we need them.

### Answering a query

Now, say you hover over `address`. The [engine][runner] asks the project for a
[`ProjectSnapshot`][snapshot]. This gives us a fixed set of inputs for the duration
of the request. We pick the [crate this file belongs to][context], convert the cursor
position to an offset in the file and use `snapshot.analysis()` to [ask about the code][hover].

This is where we need body IR. The [body reader][reader] can find the function around
the cursor without analyzing every other function in the crate. For `send_email`,
there are [two main steps][body].

1. `prepare_body` figures out what's in the body. E.g. there is a local called
   `address`, initialized with a method call on `user`.
2. `infer_body` figures out what it means. We know from the signature that `user`
   is a `&User`. We can look up the method in the impl, see that it returns a
   `&str` and conclude that `address` is a `&str`.

Note that we needed the _signature_ of `User::email` here. We didn't have to analyze
its body. And if you ask for inlay hints next, we can reuse the types we've just
inferred for `send_email`.

Functions, consts and statics can all have bodies. If you declare a function inside
another function, we process the nested bodies together with the outer one.

### What happens when you type?

Imagine that you add a couple of blank lines above `send_email`. All the positions
in the function have changed. Does it mean we have to infer the type of `address`
again?

This is why we keep the locations of things separate from the things themselves.
`prepare_body` may have to run again to give us the new positions, but `infer_body`
only reads the part of its result that didn't change. So we can show you the same
type at the new position. There's a [test for this][movement].

Now imagine you change the return type of `email` to `String`, possibly in a different
file, and don't save it. This time we _do_ need to update the type of `address`, even
though you haven't touched `send_email` at all.

For this to work, the server sends a [snapshot of the open documents][editor] along
with the request. [`Project::with_editor_snapshot`][project] uses the saved project
with the text of these files taken from the editor. We do this even before picking
the crate for a file, since you might have just typed a new `mod foo;`.

For things like folding ranges, the text of the file itself is enough. In this case
we can send just this one document.

There's one more thing to take care of. What if you changed the return type of
`email` while we were still working on the hover request? The [server checks][freshness]
whether the answer is still applicable before sending it to the editor. For
[completions][completion] we can even retry the request with the new text.

### What happens when you save?

Say you've edited `a.rs` and `b.rs`, and saved just `a.rs`. We have to be a bit careful
here. If we took the inputs from the last editor request, we'd effectively save
`b.rs` as well, as far as analysis is concerned.

So [saved changes][changes] are applied to the last accepted _saved_ inputs. We update
`a.rs`, ask for declarations again and validate the result. If that fails, we keep the
previous saved project. The next editor request still supplies the unsaved text of
`b.rs`.

Changes on disk go through the same machinery. For an ordinary edit we can reuse what
we know about the Cargo workspace. If you change `Cargo.toml` or `Cargo.lock`, add a
new binary, etc., we may need to ask Cargo for the dependency graph again.

## Memory efficiency

Memory efficiency is _the_ main goal of this project. In particular, we care a lot
about how much memory we use while you're doing absolutely nothing in the editor.

We [store query results][queries] for saved code on disk. Results that depend on
unsaved edits go into a separate, bounded cache in RAM. And some things, e.g. syntax
trees, we can drop as soon as we're done answering the query.

How do we get the allocator to actually return this memory to the OS? That's a
whole [separate chapter](../development/MEMORY.md).

## Code layout

- `crates/rust-glancer` defines the binary.
- `crates/lsp` defines the server, the engine's LSP adapter and the protocol between them.
- `crates/engine` defines the project and the actual Rust analysis. If you're looking for
  a particular editor feature, [`analysis/src/query`][features] is a good place to start.
- `crates/lib` defines the shared semi-general-purpose libraries.
- `crates/vendor` contains the [vendored parts of rust-analyzer][vendor].
- `crates/tools` contains code generation and LSP comparison tools.
- `editors/code` and `editors/zed` define the VS Code and Zed extensions.

[owner]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/server/src/engine_registry/document_owner.rs
[registry]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/server/src/engine_registry/mod.rs
[service]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/proto/src/service.rs
[initialize]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/engine/src/engine/project/mod.rs
[builder]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/indexing/builder.rs
[initial]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/indexing/initial.rs
[target]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/semantic-ir/src/build/target.rs
[parse]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/parse/src/query.rs
[items]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/item-tree/src/query.rs
[defmap]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/def-map/src/build/target.rs
[members]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/semantic-ir/src/build/members.rs
[source]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/source/src/lib.rs
[runner]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/engine/src/engine/query/mod.rs
[snapshot]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/query/snapshot.rs
[context]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/query/source.rs
[hover]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/analysis/src/query/hover/mod.rs
[reader]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/body-ir/src/store/reader.rs
[body]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/body-ir/src/build/queries.rs
[movement]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/tests/body_locations.rs
[editor]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/server/src/ingress/state/mod.rs
[project]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/project.rs
[freshness]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/server/src/methods/query_response.rs
[completion]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/server/src/methods/text_document/completion.rs
[changes]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/change/mod.rs
[queries]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/project_queries.rs
[features]: https://github.com/rust-glancer/rust-glancer/tree/main/crates/engine/analysis/src/query
[vendor]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/vendor/README.md
