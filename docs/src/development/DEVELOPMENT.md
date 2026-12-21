# Development guidelines

## Prerequisites

- `just`
- `cargo-nextest`
- `rustup component add rust-src`

On Nix, run `nix develop` to enter a shell with the prerequisites (including `rustup`, which
requires a program like nix-ld e.g. `programs.nix-ld.enable = true` on NixOS).

## Development commands

The recommended way to work with the project is via the [project Justfile](https://github.com/rust-glancer/rust-glancer/blob/main/Justfile) and
the [extension Justfile](https://github.com/rust-glancer/rust-glancer/blob/main/editors/code/Justfile).

The ones you'll probably use most often are `just test`, `just fmt` and `just lint`.
We use a separate nightly for rustfmt. You can install the same one as CI with

```sh
rustup toolchain install "$(just --evaluate rustfmt_toolchain)" --profile minimal --component rustfmt
```

`just lint` also runs Clippy and our custom lints. For the latter you'll need
`cargo-dylint` and `dylint-link`.

You can run the VS Code extension commands from the repository root, e.g.
`just client install` and `just client build`. You'll need Node.js and npm for these.
For running the extensions locally, see the instructions for
[VS Code](https://github.com/rust-glancer/rust-glancer/blob/main/editors/code/README.md#development)
and [Zed](https://github.com/rust-glancer/rust-glancer/blob/main/editors/zed/README.md#development).

## Comments philosophy

I don't believe in "code must be self-documenting"; if your code is at least somewhat
non-trivial, annotate it. The documentation should be concise; it's mostly a hint to the reader
on what they should anticipate, and should focus on the context rather than on actions.

## Testing philosophy

Snapshot tests are preferred when possible. Snapshot tests tend to both be more declarative,
allow testing more behavior, and survive refactoring much better than usual tests.

We use `expect-test` for snapshot tests in most cases.

## Benchmarking, profiling and measuring memory

If you want to know how long it takes to index a particular project or how much
memory we use, check out [profiling](PROFILING.md) and [memory](MEMORY.md).

If you want to benchmark individual parts of the analysis, there's `just bench`.
By default this includes a particular revision of rust-analyzer, which you'll need
to fetch once.

```sh
./test_targets/bench_fixtures/fetch-rust-analyzer.sh
just bench
```

Or you can pick one of the [fixtures](https://github.com/rust-glancer/rust-glancer/blob/main/test_targets/bench_fixtures/README.md)
already in the repository, e.g. `RUST_GLANCER_BENCH_TARGETS=small_app just bench`.
