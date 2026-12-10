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

To share settings for newer rules or private expanders, add a `[proc-macros]` section to `.rust-glancer/config.toml` in your Cargo workspace.

```toml
[proc-macros]
bundles = ["editor-expanders/my-fix"]
registries = ["../proc-macro-registry"]
```

To use your own settings, set `rust-glancer.procMacros` in VS Code or pass `procMacros` in the LSP initialization options. The editor replaces each list it supplies, including with `[]`. Omitted lists come from the shared file.

Paths in both forms are relative to the Cargo workspace root. For each macro, the server checks local bundles, then the listed registries in order, then its bundled expanders. A registry can be a directory or a local `.rgpack` file. Both forms accept a `disable` list to turn off individual exports by package, source, version, kind, and export name.

Reindex the workspace after editing local rules or the shared file. Restart the language server after changing editor settings.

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
