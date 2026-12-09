# Rust Glancer

An experimental LSP implementation that is optimized for low memory usage and
~instant editor restarts.

This project aims to be 90% complete, being complete enough for day-to-day work
without trying to be rust-analyzer 2.0.

See [the project docs](https://rust-glancer.github.io/docs) for more details.

## Installation

Covered in [docs](https://rust-glancer.github.io/docs/usage/INSTALL.html).

## Procedural macro expanders

Rust Glancer ships declarative proc-macro expanders that work offline. An expander describes one macro export in a `.rge` file. For example, the expander for `derive_more::Constructor` gives the editor the signature of the generated `new` method. Expanders for a package can be released together in an expander bundle.

To try a newer rule or use private expanders, put `.rust-glancer/proc-macros.toml` in your Cargo workspace. Paths are relative to the workspace root. For each macro, the server checks your bundles first, then the listed registries in order, then its bundled expanders.

```toml
bundles = ["editor-expanders/my-fix"]
registries = ["../proc-macro-registry"]
```

A registry can also be a local `.rgpack` file. The [registry guide](https://github.com/rust-glancer/proc-macro-registry#use-a-workspace-override) covers overrides and how to disable an individual expander.

After editing local expander rules or registry configuration, reindex the workspace or restart the editor to load the changes.

Use a Rust Glancer binary compatible with your registry. When editing a rule, run `rust-glancer registry check . <bundle-path>` from the registry checkout. Omit the bundle path to run every expander test.

## AI use disclaimer

This project is being built with heavy use of LLMs.
LLMs are used as a tool, not as a brain replacement.

I do consider the code to be _my_, and I am spending a lot of time caring about the code
quality. So I consider it to be rather readable and maintainable. It might not be the
idiomatic example of compiler-adjacent tooling (I don't have that much domain experience),
but I am working on improving it as I work on it.

So if it is slop, then it is _my_ slop, and the best way to help is to tell me what's
wrong. This way I will be able to learn something and hopefully make the project better.

## Acknowledgements

[rust-analyzer](https://github.com/rust-lang/rust-analyzer) is an obvious inspiration, motivation, source of learning material and the place where I've hijacked a ton of ideas. Rust is lucky to have such a great LSP, and everyone working on it is awesome.

[chalk](https://github.com/rust-lang/chalk) turned out a really pleasant project to integrate, and it comes with [lovely documentation](https://rust-lang.github.io/chalk/book/).

Without [jemalloc](https://github.com/jemalloc/jemalloc) and [tikv-jemallocator](https://github.com/tikv/jemallocator) this project wouldn't have been possible. Not only it's awesome as an allocator, but it's also saved me hundreds of hours profiling allocations.

On the same note, [mimalloc](https://github.com/microsoft/mimalloc) and [mimalloc_rust](https://github.com/purpleprotocol/mimalloc_rust) turned out to work even better for the purpose of this project.

## Contributing

See [CONTRIBUTING.md](docs/src/intro/CONTRIBUTING.md).

## License

Licensed under either of:
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
