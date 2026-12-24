# Installation

If the standard library sources are missing, Rust Glancer automatically runs
`rustup component add rust-src` for your project's toolchain. If that fails,
Rust Glancer still starts, but type inference and navigation may be incomplete.

If you use nixpkgs' `rustc`, set `RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}"`
in your development shell.

## VS Code

[Install the extension from the marketplace](https://marketplace.visualstudio.com/items?itemName=rust-glancer.rust-glancer)
or [Open VSX](https://open-vsx.org/extension/rust-glancer/rust-glancer) for forks like
Cursor and VSCodium. If you have rust-analyzer enabled, don't forget to turn it off.

The extension comes with the server. If you'd like to use your own build, set
`rust-glancer.server.path` to the path to the executable and restart the server.

### Installing from VSIX

0. You'll need Rust, Node.js and npm. I also recommend installing [just](https://github.com/casey/just).
1. Clone the [repository](https://github.com/rust-glancer/rust-glancer)
2. Run `just package-vsix` (or go to `editors/code` and run `npm install`, `npm run compile` and `npm run package:vsix`).
3. Open VS Code, navigate to extensions tab, click on `...` and choose `Install from VSIX`.
4. Pick the `.vsix` file from the `dist` directory in the repository root.
5. ???
6. PROFIT

## Zed

Install the `Rust Glancer` extension from the marketplace.

You'll need to disable rust-analyzer, which is enabled by default, and enable Rust Glancer.
Here's the minimal configuration for `settings.json`.

```json
{
  "languages": {
    "Rust": {
      "language_servers": ["rust-glancer", "!rust-analyzer"]
    }
  }
}
```

If you set `lsp.rust-glancer.binary.path`, the extension uses that executable.
Otherwise it looks for `rust-glancer` on `PATH`. If it can't find it there, it
downloads the latest stable release and keeps it up to date. You can also
[pin a version](https://github.com/rust-glancer/rust-glancer/blob/main/editors/zed/README.md#server-updates).

## nvim

There exists a [nvim-lspconfig configuration](https://github.com/neovim/nvim-lspconfig/blob/3e8d598d3b5f8338a41699c436e5fa11d2666cf0/lsp/rust_glancer.lua) contributed by
[@h-michael](https://github.com/h-michael).

You can also install Rust Glancer via [Mason](https://github.com/mason-org/mason-registry/blob/main/packages/rust-glancer/package.yaml),
thanks to [@macroexpansion](https://github.com/macroexpansion). The Mason registry
picks up new Rust Glancer releases automatically.

## Installing the server

- You can fetch prebuilt binaries on the [releases page](https://github.com/rust-glancer/rust-glancer/releases).
  We build for macOS, Linux (glibc 2.28 or newer) and Windows, for both x86-64 and ARM64.
- For Windows, there is [Scoop support](https://github.com/ScoopInstaller/Main/pull/8628).
- For Nix, the repository provides a flake (`github:rust-glancer/rust-glancer`) exposing the `rust-glancer` package.
- To build from source, run `cargo build --release -p rust-glancer` in the repository root.
  The executable will be in `target/release`.

## Other editors

Typically all you need is to tell the editor to run `rust-glancer lsp` for Rust files.
Don't forget the `lsp` argument. The server communicates over stdin/stdout.
