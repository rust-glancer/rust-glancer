# Profiling rust-glancer

If you're trying to figure out why indexing takes so long, a good place to start is

```sh
just analyze test_targets/bench_fixtures/small_app --profile
just analyze test_targets/bench_fixtures/small_app --profile --load
```

You can replace `test_targets/bench_fixtures/small_app` with the path to any project
you want to analyze. Use the directory containing `Cargo.toml`. You'll need `rust-src`
for the toolchain used by that project.

The order here is important. By default `analyze` invalidates the cache it opens,
so the first command tells you what happens when you open a project for the first
time. The second one tells you what happens when you open it again. You can also
[use a separate cache](MEMORY.md#peak-rss) for this experiment.

## Reading the report

`--profile` without any arguments enables the `default` set of metrics. There are
a couple of things worth paying attention to.

- `Declaration demand` is how long we spent asking for the declarations of all the
  targets. This includes checking if we can reuse the results of previous queries.
- `Source validation` is how long we spent making sure the files we read haven't
  changed in the meantime.
- `Query operation total` includes both of the above. The `after project` checkpoint
  also includes opening the database before indexing and writing pending results
  to disk afterwards.

Loading Cargo metadata and looking for the standard library happen before all of
this. You can see these timings in `analysis setup` if you add `-m`, or in the JSON
report.

Now, if you look at the Ajika counters, you'll probably notice that even on the
_first_ run you have a ridiculous number of cache hits. How come?

Say, a hundred crates depend on `serde`. We only have to compute its declarations
once. All the other crates can already reuse them within the same run. So if you're
interested in how much work we managed to avoid on restart, compare `Queries executed`
and `Query records validated` between the two runs. `Values decoded` will give you
an idea of how much of the cached data we actually had to deserialize.

One more quirk. We can put off writing results to disk until after the query operation
finishes. So seeing `0 B` written _during the query operation_ doesn't mean that
your next run will have to start from scratch.

## Collecting more data

Run `just analyze --help` to see the available selectors. E.g. if you suspect that
macro expansion is slow, try

```sh
just analyze test_targets/bench_fixtures/small_app --profile default,macros
```

This adds macro expansion counters, timings and tables grouped by macro name.
`--profile all` enables all registered metrics. Keep in mind that we only measure
what we actually do. E.g. enabling body inference metrics doesn't make indexing
[infer all the bodies](../architecture/ARCHITECTURE.md#answering-a-query).

Profiling is done primarily with the [rg_profile][profile] crate. It provides counters,
gauges, timers and checkpoints. You can think of a checkpoint as a row in a table
with a fixed set of columns.

Each metric has a scope in the form of `foo.bar.baz`. Selecting `foo.bar` enables
`foo.bar` and `foo`, but leaves `foo.bar.baz` alone. E.g. `default` is an
[alias][aliases] for `project.build.ajika`, so it also enables `project.build`.

The best way to learn the syntax is to look at the [metrics in rg_project][metrics]
and the doc comment on the [`declare_metrics` macro][declare].

[profile]: https://github.com/rust-glancer/rust-glancer/tree/main/crates/lib/profile
[aliases]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/rust-glancer/src/analyze/profile.rs
[metrics]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/engine/project/src/profile/metrics.rs
[declare]: https://github.com/rust-glancer/rust-glancer/blob/main/crates/lib/profile/src/macros.rs

## Memory

Memory profiling is explained in greater detail in the [memory chapter](MEMORY.md).
Measuring memory takes time, so if you care about timings, run the command without
`-m` / `--memory` first.

## Reporting

- `--format text` (default) prints the report to the terminal.
- `--format html` writes a timestamped report to `target/rust_glancer/report`
  under the directory you ran the command from. Especially useful with
  `--profile all --memory`, when the output gets a bit too big for the terminal.
- `--format json` gives you the data if you want to process it with a script.
- `--format rich-json` gives you the report with its sections and tables if you
  want to render it yourself.
