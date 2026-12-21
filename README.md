# Rust Glancer

A Rust language server optimized for low idle RAM usage and ~instant editor restarts.

Rust Glancer aims to be as complete as rust-analyzer, while keeping memory low and comparable performance.

It does so by using various experimental tricks, such as:

- Using [ajika](https://rust-glancer.github.io/blog/persistent-incrementality-in-rust/) for persistent incrementality.
- Using [pre-written proc macro expanders](https://rust-glancer.github.io/blog/expanding-proc-macros-without-executing-them/) to avoid having to actually compile and execute procedural macros.
- Not actively executing build scripts for users, but rather discover the artifacts user already has from their own compilation.

At the same time, Rust Glancer has "no untrusted code execution" policy by default, meaning that it won't run `cargo check` / `cargo clippy` for you _by default_. This means that out of the box you won't get compile errors and warnings on save. It's supported, however, and you can enable it in settings.

Otherwise, Rust Glancer positions itself as a language server that tries to experiment as much as possible and look for unconventional solutions that can improve user experience. If we consider rust-analyzer as a project that aims to mirror Rust compiler as close as possible, then Rust Glancer likes to investigate various shenanigans if they can improve user experience.

## Docs

- [Installation](https://rust-glancer.github.io/docs/usage/INSTALL.html) 
- [Configuration](https://rust-glancer.github.io/docs/usage/CONFIGURE.html)
- [Project docs](https://rust-glancer.github.io/docs)

## AI use disclaimer

This project is being built with heavy use of LLMs.
LLMs are used as a tool, not as a brain replacement.

I do consider the code to be _mine_, and I spend a lot of time on code quality.

So if it is slop, then it is _my_ slop, and the best way to help is to tell me what's
wrong. This way I will be able to learn something and hopefully make the project better.

## Acknowledgements

[rust-analyzer](https://github.com/rust-lang/rust-analyzer) is an obvious inspiration, motivation, source of learning material and the place where I've hijacked a ton of ideas. Rust is lucky to have such a great LSP, and everyone working on it is awesome.

Initially, [chalk](https://github.com/rust-lang/chalk) was used for trait solving. It turned out a really pleasant project to integrate, and it comes with [lovely documentation](https://rust-lang.github.io/chalk/book/). I've since switched to [rustc's trait solver](crates/engine/ty/src/solver/mod.rs).

[jemalloc](https://github.com/jemalloc/jemalloc) / [tikv-jemallocator](https://github.com/tikv/jemallocator) and [mimalloc](https://github.com/microsoft/mimalloc) / [mimalloc_rust](https://github.com/purpleprotocol/mimalloc_rust) are both very important for achieving low memory goals of the project.

## Contributing

See [CONTRIBUTING.md](docs/src/intro/CONTRIBUTING.md).

## License

Licensed under either of:
- Apache License, Version 2.0 ([LICENSE-APACHE](LICENSE-APACHE))
- MIT license ([LICENSE-MIT](LICENSE-MIT))

at your option.
