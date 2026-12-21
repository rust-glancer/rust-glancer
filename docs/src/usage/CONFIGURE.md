# Configuration

Cargo diagnostics are **disabled by default**. You might already be using something
like [bacon](https://github.com/canop/bacon), in which case there's no point in
running `cargo check` twice.

## Where do I put the settings?

Say, you want to run `cargo clippy` on save. In VS Code, you can either go to settings and
search for "Rust Glancer", or add the following to `settings.json`.

```json
{
  "rust-glancer.diagnostics.onSave": true,
  "rust-glancer.diagnostics.command": "clippy"
}
```

Other LSP clients can pass the same settings in `initializationOptions`. Drop the
`rust-glancer.` prefix and group the settings by section. E.g. in Zed the same thing
would look like this.

```json
{
  "lsp": {
    "rust-glancer": {
      "initialization_options": {
        "diagnostics": {
          "onSave": true,
          "command": "clippy"
        }
      }
    }
  }
}
```

Restart the language server after changing its settings. In VS Code there's a
`Rust Glancer: Restart Server` command for that.

## Diagnostics

- `diagnostics.onStartup` and `diagnostics.onSave` are independent. You can enable either
  or both.
- `diagnostics.command` is a Cargo subcommand, e.g. `check` (the default) or `clippy`.
  Put additional arguments in `diagnostics.cargoArguments`. The default is `["--workspace"]`.
  If you add an argument and still want to check the whole workspace, keep `--workspace`
  in the list.
- `diagnostics.extraEnv` lets you set environment variables just for this command,
  e.g. `{ "RUSTFLAGS": "--cfg tokio_unstable" }`.

## Cargo and cfg

By default we use the host target and the default Cargo features. You can change that
with `cargo.target`, `cargo.allFeatures`, `cargo.noDefaultFeatures` and `cargo.features`.
We also pass these settings to Cargo when running diagnostics.

We enable `cfg(test)` for workspace packages by default, so that you can actually work
on your tests. This also makes us pass `--all-targets` to Cargo for diagnostics. Set
`cfg.test` to `false` to turn this off.

`cfg.atoms` lets you enable additional cfgs for analysis, e.g. `["tokio_unstable"]`.
Only names are supported here. If you also want Cargo to see that cfg when running
diagnostics, see the `RUSTFLAGS` example above.

### Cargo overrides

Imagine that you have two projects open in one VS Code window. One compiles to RISC-V
only, the other is only for Linux. `cargo.overrides` lets you configure the target
and features _per Cargo workspace_.

The field is an array of objects. Each object has a `path` for the exact Cargo workspace root,
absolute or relative to a VS Code workspace folder. It can override `target`, `allFeatures`,
`noDefaultFeatures`, and `features`. Anything you omit is inherited. E.g. setting
`features` to `[]` clears the list of extra features for this workspace.

```json
{
  "rust-glancer.cargo.overrides": [
    {
      "path": "firmware",
      "target": "riscv32imac-unknown-none-elf",
      "noDefaultFeatures": true,
      "features": ["board-v1"]
    }
  ]
}
```

## Inlay hints

If the type hints take up too much space, try lowering `inlayHints.maxLength` (25 by
default). This is a soft limit, since we don't want to cut a type name in half. You
can hover over the hint to see the full type. Set it to 0 to disable shortening by length.

## Procedural macros

The [procedural macro settings](PROC_MACROS.md#configuration) control which expander bundles
and registries Rust Glancer uses. They can be shared in `.rust-glancer/config.toml` or set in the editor.

## Running and debugging in VS Code

In a trusted workspace, look for `Run` and `Debug` above `main`, tests and modules with tests.
You can also use `Rust Glancer: Run Target...` to start a binary while editing a library.
Once you pick a target, the extension saves pending Rust edits in that workspace folder
before building.

If you don't want the links above your code, set `rust-glancer.run.codeLens` and
`rust-glancer.debug.codeLens` to `false`. These are VS Code extension settings.
See the [extension README](https://github.com/rust-glancer/rust-glancer/blob/main/editors/code/README.md#running-and-debugging-rust)
for debugger setup, arguments and examples.
