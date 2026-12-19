import * as vscode from "vscode";

import { EXTENSION_COMMANDS } from "../commands";
import { ExtensionConfig, RunConfig } from "../config";
import type { LanguageClientSlot } from "../language-client/language-client-slot";
import { extraEnv } from "../language-client/server";
import {
  type CargoRunnable,
  type RunnableRequest,
  checkWorkspaceTrust,
  runnableId,
  selectRunnable,
} from "./runnables";

export function registerRunning(slot: LanguageClientSlot): vscode.Disposable {
  let last: RunnableRequest | undefined;

  async function run(request: RunnableRequest): Promise<boolean> {
    try {
      checkWorkspaceTrust();
      const selection = await selectRunnable(slot, "Run", request);
      if (!selection) return false;
      const { document, target } = selection;
      await vscode.tasks.executeTask(cargoTask(document, target));
      last = { uri: document.uri, runnable: runnableId(target) };
      return true;
    } catch (error) {
      if (error instanceof vscode.CancellationError) return false;
      const message = error instanceof Error ? error.message : String(error);
      void vscode.window.showErrorMessage(`Rust Glancer: ${message}`);
      return false;
    }
  }

  return vscode.Disposable.from(
    vscode.commands.registerCommand(
      EXTENSION_COMMANDS.run,
      (uri?: vscode.Uri, runnable?: RunnableRequest["runnable"]) => run({ uri, runnable }),
    ),
    vscode.commands.registerCommand(EXTENSION_COMMANDS.runAtCursor, () => run({ atCursor: true })),
    vscode.commands.registerCommand(EXTENSION_COMMANDS.rerunLast, () => {
      if (last) return run(last);
      void vscode.window.showInformationMessage("No Rust target has been run yet.");
      return false;
    }),
  );
}

/** Cargo runs the program itself. VS Code owns the terminal and can stop the whole task. */
function cargoTask(document: vscode.TextDocument, target: CargoRunnable): vscode.Task {
  const settings = RunConfig.read(document);
  const { cargoArgs, executableArgs, workspaceRoot } = target.args;
  const args = [...cargoArgs, ...settings.cargoArgs];
  const programArgs = [...executableArgs, ...settings.args];
  if (programArgs.length) args.push("--", ...programArgs);

  const env = { ...extraEnv(ExtensionConfig.read()), ...settings.env };
  const cargo = env.CARGO || process.env.CARGO || "cargo";
  const task = new vscode.Task(
    { type: "rust-glancer", target: target.label, workspaceRoot },
    vscode.workspace.getWorkspaceFolder(document.uri) ?? vscode.TaskScope.Workspace,
    target.label,
    "Rust Glancer",
    new vscode.ProcessExecution(cargo, args, { cwd: workspaceRoot, env }),
  );
  task.group = target.action === "binary" ? vscode.TaskGroup.Build : vscode.TaskGroup.Test;
  task.presentationOptions = {
    focus: false,
    reveal: vscode.TaskRevealKind.Always,
    panel: vscode.TaskPanelKind.Shared,
    clear: true,
  };
  return task;
}
