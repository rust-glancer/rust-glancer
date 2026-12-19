/**
 * Inline actions, the command palette and F5 all ask VS Code to start a
 * "rust-glancer" session. We decide what to build in the configuration provider
 * so a saved launch.json entry follows the same steps as a click in the editor.
 */
import * as path from "node:path";
import * as vscode from "vscode";

import { EXTENSION_COMMANDS } from "../commands";
import { DebugConfig, ExtensionConfig } from "../config";
import type { LanguageClientSlot } from "../language-client/language-client-slot";
import { buildEnv } from "../language-client/server";
import { isRustFile } from "../utils/lsp-utils";
import {
  DEBUG_TYPE,
  adapterOptions,
  adapterType,
  nativeAdapter,
  nativeEnvironment,
} from "./debug-adapter";
import { DebugBuild, type CargoRunnable } from "./debug-cargo";
import { selectDebugTarget } from "./debug-target";

const DEFAULT_NAME = "Debug Rust";

export function registerDebugging(slot: LanguageClientSlot): vscode.Disposable {
  const provider = new DebugConfigurationProvider(slot);
  return vscode.Disposable.from(
    provider,
    vscode.commands.registerCommand(EXTENSION_COMMANDS.debug, (uri?: vscode.Uri, label?: string) =>
      startDebugging({ uri, label }),
    ),
    vscode.commands.registerCommand(EXTENSION_COMMANDS.debugAtCursor, () =>
      startDebugging({ atCursor: true }),
    ),
    vscode.debug.registerDebugConfigurationProvider(DEBUG_TYPE, provider),
    vscode.debug.registerDebugAdapterDescriptorFactory(DEBUG_TYPE, {
      createDebugAdapterDescriptor: nativeAdapter,
    }),
  );
}

function startDebugging(options: { uri?: vscode.Uri; label?: string; atCursor?: boolean }) {
  const resource = options.uri ?? vscode.window.activeTextEditor?.document.uri;
  if (!resource || resource.scheme !== "file") {
    void vscode.window.showWarningMessage("Open a Rust file to choose a debug target.");
    return false;
  }
  return vscode.debug.startDebugging(vscode.workspace.getWorkspaceFolder(resource), {
    type: DEBUG_TYPE,
    request: "launch",
    name: options.label ?? DEFAULT_NAME,
    sourceFile: resource.fsPath,
    runnable: options.label,
    atCursor: options.atCursor ?? false,
  });
}

class DebugConfigurationProvider implements vscode.DebugConfigurationProvider, vscode.Disposable {
  private readonly output = vscode.window.createOutputChannel("Rust Glancer Debug");
  private readonly launches = new Set<AbortController>();

  constructor(private readonly slot: LanguageClientSlot) {}

  dispose(): void {
    for (const launch of this.launches) launch.abort();
    this.output.dispose();
  }

  async resolveDebugConfiguration(
    folder: vscode.WorkspaceFolder | undefined,
    config: vscode.DebugConfiguration,
    token?: vscode.CancellationToken,
  ): Promise<vscode.DebugConfiguration | undefined> {
    if (!vscode.workspace.isTrusted) {
      void vscode.window.showErrorMessage("Trust this workspace before debugging Rust.");
      return undefined;
    }

    // An explicit executable or PID already identifies the program. Keep our
    // debug type so VS Code starts the local lldb-dap without consulting Cargo.
    if (config.request === "attach" || config.program) {
      const { env } = config;
      return { ...config, env: env && !Array.isArray(env) ? nativeEnvironment(env) : env };
    }

    // Each launch can be cancelled independently, either by VS Code here
    // or by the user cancelling the Cargo progress notification below.
    if (token?.isCancellationRequested) return undefined;
    const controller = new AbortController();
    this.launches.add(controller);
    const cancel = token?.onCancellationRequested(() => controller.abort());
    try {
      return await this.resolveLaunch(folder, config, controller, token);
    } catch (error) {
      if (controller.signal.aborted || error instanceof vscode.CancellationError) return undefined;

      const message = error instanceof Error ? error.message : String(error);
      this.output.appendLine(message);
      this.output.show(true);
      void vscode.window.showErrorMessage(`Rust Glancer: ${message}`);
      return undefined;
    } finally {
      this.launches.delete(controller);
      cancel?.dispose();
    }
  }

  private async resolveLaunch(
    folder: vscode.WorkspaceFolder | undefined,
    config: vscode.DebugConfiguration,
    controller: AbortController,
    token?: vscode.CancellationToken,
  ): Promise<vscode.DebugConfiguration | undefined> {
    // We consume the target selection and build settings here. Other fields
    // such as cwd and stopOnEntry pass through to the chosen debugger.
    const { sourceFile, runnable, atCursor = true, cargoArgs, args, env, ...launch } = config;

    const editor = vscode.window.activeTextEditor;
    const expand = (value: string) => expandBuildValue(value, folder, editor);
    let document = editor?.document;
    if (sourceFile) {
      const file = path.resolve(folder?.uri.fsPath ?? "", expand(sourceFile));
      document = await vscode.workspace.openTextDocument(file);
    }
    if (!document || !isRustFile(document)) throw new Error("Open a Rust file to debug.");

    const session = this.slot.current();
    if (!session?.isRunning()) throw new Error("Start the Rust Glancer server before debugging.");
    if (document.isDirty && !(await document.save())) return undefined;

    // A saved configuration can point at a different file than the active editor.
    const cursor = atCursor && editor?.document === document ? editor.selection.active : undefined;
    const target = await selectDebugTarget(session, document, runnable, cursor, token);
    if (!target || controller.signal.aborted) return undefined;

    const settings = DebugConfig.read(document, { cargoArgs, args, env });
    const type = adapterType(settings);
    const environment = Object.fromEntries(
      Object.entries(settings.env).map(([key, value]) => [key, expand(value)]),
    );
    const cargoEnv = { ...buildEnv(ExtensionConfig.read()), ...environment };
    const program = await this.build(target, settings.cargoArgs.map(expand), cargoEnv, controller);
    const options = await adapterOptions(type, environment, target.args.workspaceRoot, cargoEnv);
    if (controller.signal.aborted) return undefined;

    // A user can override adapter defaults, but the selected Cargo executable
    // and its test filter always belong to this launch.
    return {
      cwd: target.args.cwd,
      ...options,
      ...launch,
      name: launch.name && launch.name !== DEFAULT_NAME ? launch.name : target.label,
      type,
      request: "launch",
      program,
      args: [...target.args.executableArgs, ...settings.args],
    };
  }

  private build(
    target: CargoRunnable,
    extraArgs: string[],
    env: NodeJS.ProcessEnv,
    controller: AbortController,
  ): Thenable<string> {
    const build = new DebugBuild(target.args, extraArgs);
    const progress = {
      location: vscode.ProgressLocation.Notification,
      title: `Building ${target.label}`,
      cancellable: true,
    };
    return vscode.window.withProgress(progress, async (_, token) => {
      const cancel = token.onCancellationRequested(() => controller.abort());
      try {
        return await build.run(env, controller.signal, (text) => this.output.append(text));
      } finally {
        cancel.dispose();
      }
    });
  }
}

/** Cargo runs before VS Code expands the adapter configuration. Only expand
 * build inputs here. Commands and interactive inputs belong to VS Code. */
function expandBuildValue(
  value: string,
  folder: vscode.WorkspaceFolder | undefined,
  editor: vscode.TextEditor | undefined,
): string {
  return value.replace(/\$\{([^}]+)\}/g, (placeholder, variable: string) => {
    if (variable.startsWith("env:")) return process.env[variable.slice(4)] ?? "";
    if (variable === "workspaceFolder" && folder) return folder.uri.fsPath;
    if (variable.startsWith("workspaceFolder:")) {
      const name = variable.slice("workspaceFolder:".length);
      const match = vscode.workspace.workspaceFolders?.find((item) => item.name === name);
      if (match) return match.uri.fsPath;
    }
    if (editor && variable === "file") return editor.document.uri.fsPath;
    if (editor && variable === "fileDirname") return path.dirname(editor.document.uri.fsPath);
    throw new Error(`Cannot resolve ${placeholder} before the Cargo build.`);
  });
}
