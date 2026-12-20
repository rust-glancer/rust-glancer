# Rust Glancer for Zed

This extension connects Zed's built-in Rust language support to
`rust-glancer lsp`. It uses an explicitly configured executable or one installed
on `PATH` when available. Otherwise, the extension downloads Rust Glancer from
GitHub and keeps it in Zed's extension work directory.

Managed installation is available for:

- macOS on Apple Silicon and Intel
- Linux with glibc 2.28 or newer on AArch64 and x86-64
- Windows on AArch64 and x86-64

Other platforms can still use the extension by configuring a compatible
`rust-glancer` executable explicitly.

## Server updates

By default, the extension checks for the latest stable Rust Glancer release when
the language server starts. It reuses a successful check for one hour. If the
check or download fails, it starts the newest installed version it can find.
Updates never restart a running server.

To stay on a specific release or roll back, set `server_version` to a
[release tag](https://github.com/rust-glancer/rust-glancer/releases) in your
Zed settings.

```json
{
  "lsp": {
    "rust-glancer": {
      "settings": {
        "server_version": "v0.5.3"
      }
    }
  }
}
```

Use a stable tag of the form `vX.Y.Z`. A pinned server is downloaded once and
reused without checking for updates. If the requested version is unavailable,
Zed reports an error. Set `server_version` to `"latest"` or remove it to resume
automatic updates. Run `editor: restart language server` to apply the change.

The extension never updates a binary found via `binary.path` or `PATH`.
These take precedence over `server_version`.

## Development

Build the language server first:

```text
cargo build --release -p rust-glancer
```

In Zed, run `zed: extensions`, choose **Install Dev Extension**, and select the
`editors/zed` directory from this repository.

For a deterministic local setup, add the following project settings and replace
the binary path with the path to this checkout:

```json
{
  "languages": {
    "Rust": {
      "language_servers": ["rust-glancer", "!rust-analyzer"]
    }
  },
  "lsp": {
    "rust-glancer": {
      "binary": {
        "path": "/absolute/path/to/rust-glancer/target/release/rust-glancer",
        "arguments": ["lsp"]
      }
    }
  }
}
```

The extension uses `["lsp"]` when `binary.arguments` is omitted. If arguments
are configured, they replace that default and must retain the `lsp` subcommand.

Rust Glancer applies its server-side configuration defaults when no
initialization options are provided. Overrides use Zed's standard
`initialization_options` object:

```json
{
  "lsp": {
    "rust-glancer": {
      "initialization_options": {
        "cfg": {
          "test": true,
          "atoms": []
        },
        "diagnostics": {
          "onSave": true,
          "command": "check",
          "cargoArguments": ["--workspace"]
        }
      }
    }
  }
}
```

See the project configuration guide at
[`docs/src/usage/CONFIGURE.md`](../../docs/src/usage/CONFIGURE.md) for the full
set of initialization options.

To enable server logs, set an environment override on the language-server
binary:

```json
{
  "lsp": {
    "rust-glancer": {
      "binary": {
        "env": {
          "RUST_GLANCER_LOG": "rg_lsp_server=debug,rg_lsp_engine=debug"
        }
      }
    }
  }
}
```

Use Zed's `dev: open language server logs`, `editor: restart language server`,
and `editor: stop language server` actions while troubleshooting.

## Building the extension

The Zed extension is versioned independently of the server. Bump `version` in
`extension.toml` when publishing a change to the extension.

Zed compiles development extensions automatically. To check the WebAssembly
build directly:

```text
rustup target add wasm32-wasip2
cargo build -p rust-glancer-zed --target wasm32-wasip2
```
