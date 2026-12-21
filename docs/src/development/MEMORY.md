# Memory approach

## Offloading & purging

The two biggest memory savers in this project are offloading and memory purging.

Offloading lets us write computed analysis data to disk and only load
the relevant bits when we need them.

Purging is an allocator feature that lets us ask the allocator to return
memory to the system. Say, we've just dropped a bunch of syntax trees.
As far as Rust is concerned, we've freed the memory. As far as the OS is
concerned, our process might still be using exactly as much RAM as before.
The allocator can keep the pages around in case we need them again.

This is somewhat unfortunate for an LSP. We can do a lot of work in a couple
of seconds, and then you go grab a coffee and we sit there doing absolutely
nothing. We'd really like to give this memory back _before_ you go grab a coffee.

### Allocator choice

We use `mimalloc` by default. We disable its arenas, since in our benchmarks they
increased RSS quite a bit for a very modest performance boost. We also call
`mi_collect(true)` after indexing, after updating the saved project and when the
engine goes idle. This collects the calling thread's heap, including deferred frees
and retired pages that might otherwise stay around until more allocator activity.
The setup and collection live in the
[`mimalloc` backend](https://github.com/rust-glancer/rust-glancer/blob/main/crates/rust-glancer/src/memory/mimalloc.rs).

`jemalloc` exposes more detailed allocation stats. To try it on a supported
platform, build `rust-glancer` with
`--no-default-features --features jemalloc-stats`. We flush the current thread's cache
and ask all arenas to release unused pages in the
[`jemalloc` backend](https://github.com/rust-glancer/rust-glancer/blob/main/crates/rust-glancer/src/memory/jemalloc.rs).

#### Mimalloc address hints

Disabling arenas also means that requests for fresh allocator pages reach the OS more often.
Mimalloc normally suggests aligned virtual addresses for these requests, advancing through
new address ranges each time. Its two-level page map needs a 64 KiB lookup table for each
512 MiB address region it visits. Freeing an allocation clears entries in that table, but
the table itself stays allocated until allocator teardown. Repeated queries can therefore
grow idle RSS even when their allocations have been freed. `mi_collect(true)` cannot release
these tables. See [issue #268](https://github.com/rust-glancer/rust-glancer/issues/268).

We build mimalloc with `MI_NO_ALIGNED_HINT=1` to let the OS choose addresses and reuse freed
ranges. Allocation alignment is still enforced: if a mapping is not aligned, mimalloc can
request a larger mapping and use an aligned part of it. This can cost extra OS calls, but
avoiding retained metadata matters more for our idle-memory goal. The switch allows address
reuse; it does not make page-map tables reclaimable or guarantee a fixed metadata size.

The define is supplied through `CFLAGS` and `CXXFLAGS` in
[`.cargo/config.toml`](https://github.com/rust-glancer/rust-glancer/blob/main/.cargo/config.toml).
Both are needed because the bindings compile mimalloc as C++ on MSVC. These flags also reach
other native builds; the macro is specific to mimalloc. This keeps the allocator policy in
the repository while using the published dependency unchanged.

Cargo keeps existing environment values for these variables. If you set custom `CFLAGS` or
`CXXFLAGS`, include `-DMI_NO_ALIGNED_HINT=1` in them. Build from the repository directory or
one of its subdirectories so Cargo discovers the configuration; from elsewhere, pass
`--config /path/to/rust-glancer/.cargo/config.toml` to Cargo explicitly.

### What stays in RAM?

Imagine that you open a project, ask for completions, type one more letter and
ask for completions again. If we wrote everything to disk after the first request
and immediately read it back for the second one, it would be a bit silly.

So there are several different lifetimes to keep in mind.

- Some things, e.g. [syntax trees][syntax], are only shared within one operation.
  If two queries need to parse the same file with the same edition, they can share
  the result. Once the operation is over, we can drop the tree.
- Results for saved code can wait in RAM until we have enough of them to write to
  disk, or until the [engine goes idle][dispatcher]. In the meantime the next request
  can reuse them.
- Results that depend on unsaved changes go into a separate session cache. It has
  limits on the number of entries, their estimated size and how long they can sit
  there unused. Evicting a result doesn't lose your edits. We still have the source
  text from the editor.
- Some things we need for as long as the project is open. E.g. we keep the Cargo
  workspace metadata, the mapping from files to targets and the information needed
  to check which version of a file we've read.

The storage setup lives in [`ProjectQueries`][queries]. The size limits there apply
to _encoded_ data. The same objects can take up quite a bit more space in RAM.

Say, we want to know which files belong to a crate. We've collected this information
when we built the declarations for the crate. It would be rather unfortunate if to
get a list of files we had to read and deserialize all the declarations as well.
So [`TargetDeclarations`][declarations] has several independently readable outputs.
On startup we can read the metadata with the list of files and leave the items
themselves on disk.

## Memory optimizations

### Allocator stats & notation

Let's run [`analyze`](PROFILING.md) on the `small_app` fixture from the repository.
Here's a part of the output with the default allocator.

```text
$ just agent-debug --measure --isolated-cache docs-profile analyze test_targets/bench_fixtures/small_app --profile -m
# .. some parts omitted
memory:
  retained: 2.9 MiB
  aggregate buckets: 108
  by component:
      bytes  label
    1.8 MiB  project.queries
    1.1 MiB  project.state
    1.6 KiB  project
# ..
  Build checkpoints:
     phase  elapsed  rg_retained  a_allocated  a_backed  a_resident  a_mapped  checkpoint
    2.34 s   2.34 s      2.9 MiB            -  70.1 MiB    50.9 MiB         -  after project

agent-debug: peak RSS MiB min/median/max: 1459.8 / 1459.8 / 1459.8
```

So, how much memory did we use? 2.9 MiB, 50.9 MiB or almost 1.5 GiB?

- `rg_retained` is our own estimate of the size of the `Project` after indexing
  and collection. This is the 2.9 MiB. We can also see _what_ we're keeping and
  _where_. E.g. in this run a bit more than half of it is in `project.queries`.
  We count the inputs and estimate the size of the interner there, but we can't
  account for the entire heap of Ajika.
- `a_resident` here is the RSS reported by mimalloc at the same point in time,
  50.9 MiB. This includes a lot more than our `Project`. `a_backed` is the amount
  of memory mimalloc reports as committed.
- The last line is the peak RSS of the command, measured separately by the OS.
  Quite a lot of allocations have come and gone by the time we print the
  `after project` checkpoint.

The actual numbers will vary, of course. The important bit is that it's quite possible
to improve one of them without affecting the other two much.

The dashes in the table mean that the allocator doesn't provide these counters.
With `jemalloc-stats` you get a slightly different picture.

- `a_allocated` is the memory the application is actually using.
- `a_backed` is the size of the active pages serving these allocations. It is normal
  for it to be somewhat higher, since we typically don't fully utilize each page.
- `a_resident` is jemalloc's estimate of resident memory, including allocator metadata.
- `a_mapped` is the size of the mappings reported by jemalloc.

Here are a couple of heuristics I find useful with jemalloc.

1. `a_allocated << a_backed` -- likely a fragmentation issue. There are few allocations,
   but they take up a lot of pages. Purging won't help much here.
2. `a_backed << a_resident` -- we might have a lot of unused pages that the allocator
   hasn't returned to the OS yet. Try purging and see if it helps.

[syntax]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/parse/src/query.rs
[dispatcher]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/engine/src/engine/dispatcher.rs
[queries]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/project_queries.rs
[declarations]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/semantic-ir/src/build/target.rs

### Allocation lifetimes

One of the things worth thinking about when working on memory usage is how long
different allocations live.

Imagine that during indexing we allocate a lot of temporary objects, and in between
them we allocate a handful of things that have to live as long as the project does.
At the end of indexing we drop all the temporary objects, and... Well, turns out
there's a tiny allocation left on every other page, so we can't return these pages
to the OS.

One way to deal with this is to move the things we want to keep close together.
E.g. during [collection][queries] we move the retained source data and let Ajika
repack its interner. The order here matters. When we replace the saved project,
we [drop the previous state][changes] first, so that it can't keep the old allocations
alive.

[changes]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/change/mod.rs

### Eager eviction

For example, after a query we can drop the text of the saved files we've read.
If we need the text again, we can read it from disk. There's a catch, though.
What if the file has changed in the meantime?

We [check the revision][source] when we read it back. If it doesn't match, the
engine has to [process the change][stale] before we can answer the query. Otherwise
we could end up with declarations from one version of the file and function bodies
from another.

[source]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/source/src/entry.rs
[stale]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lsp/engine/src/engine/query/lifecycle.rs

## Memory tooling & techniques

### `MemorySize` & `Shrink`

- `MemorySize` allows recording the size of the object, including not only the shallow
  size of the object itself, but also the size of its children and approximate overhead.
  It can distinguish certain and approximate allocations, and it can record what is being
  allocated and where (e.g. object type and object scope). These measurements are not
  automatic, but derive support makes them convenient to add in all the necessary
  places.
- `Shrink` allows recursively shrinking allocations, where possible. It is mainly relevant
  for stored `std`-backed containers with a `shrink_to_fit` method. During indexing, quite
  a lot of containers might have unpredictable size and end up with spare allocated capacity.

`MemorySize` and `Shrink` usually go hand in hand -- if you want to measure something, you
probably also want to shrink it, and if you want to shrink something, it is certainly worth
measuring.

### Peak RSS

On macOS and Linux, `just agent-debug --measure` will measure peak RSS for you.
E.g. to compare indexing from scratch with restarting the editor, run

```sh
just agent-debug --measure --isolated-cache example analyze test_targets/bench_fixtures/small_app --profile
just agent-debug --measure --isolated-cache example analyze test_targets/bench_fixtures/small_app --profile --load
```

The first command populates the cache and the second one reuses it. Use the same
name (`example` here) for both runs. This keeps the experiment in
`target/agent-debug/cache`, away from the cache you use in the editor.

The runner measures the executable separately from the Cargo build. You can also
use `just agent-debug last` to see the measurements for the last run.
