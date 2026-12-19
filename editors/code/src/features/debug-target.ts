/**
 * The server lists both source locations and whole Cargo targets. Only entries
 * with a location get an inline Debug action. The picker can show all of them.
 */
import * as vscode from "vscode";
import type { Range } from "vscode-languageclient/node";

import { EXTENSION_COMMANDS } from "../commands";
import { DebugConfig } from "../config";
import type { LanguageClientSession } from "../language-client/language-client-session";
import type { CargoRunnable } from "./debug-cargo";

export function registerDebugLenses(
  session: LanguageClientSession,
  refresh: vscode.EventEmitter<void>,
  log: vscode.LogOutputChannel,
): vscode.Disposable {
  const provider: vscode.CodeLensProvider = {
    onDidChangeCodeLenses: refresh.event,
    async provideCodeLenses(document, token) {
      if (!session.isRunning() || !DebugConfig.read(document).codeLens) return [];

      try {
        const entries = await session.runnables(document, token);
        if (token.isCancellationRequested) return [];

        const lenses: vscode.CodeLens[] = [];
        for (const { label, location } of entries) {
          if (!location) continue;
          const range = editorRange(location.targetSelectionRange);
          const command = {
            title: "$(debug-alt) Debug",
            tooltip: `Debug ${label}`,
            command: EXTENSION_COMMANDS.debug,
            // Look up the target again after saving. A command link should never
            // supply the Cargo command that the extension will run.
            arguments: [document.uri, label],
          };
          lenses.push(new vscode.CodeLens(range, command));
        }
        return lenses;
      } catch (error) {
        if (!token.isCancellationRequested && !(error instanceof vscode.CancellationError)) {
          log.warn(`Could not load debug actions: ${String(error)}`);
        }
        return [];
      }
    },
  };

  return vscode.Disposable.from(
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (event.affectsConfiguration("rust-glancer.debug.codeLens")) refresh.fire();
    }),
    vscode.languages.registerCodeLensProvider({ scheme: "file", language: "rust" }, provider),
  );
}

/** A saved target or an inline action names a specific test or binary.
 * If it disappeared, don't silently launch a different one at the cursor. */
export async function selectDebugTarget(
  session: LanguageClientSession,
  document: vscode.TextDocument,
  label: string | undefined,
  cursor: vscode.Position | undefined,
  token?: vscode.CancellationToken,
): Promise<CargoRunnable | undefined> {
  const entries = await session.runnables(document, token);
  if (token?.isCancellationRequested) return undefined;
  if (entries.length === 0) throw new Error("No Cargo debug targets found for this file.");

  if (label) {
    const match = entries.find((entry) => entry.label === label);
    if (!match) throw new Error(`Debug target "${label}" is no longer available in this file.`);
    return match;
  }

  // A cursor inside a test also belongs to its enclosing module. The server
  // lists the test first so that F5 picks the smallest matching target.
  if (cursor) {
    for (const entry of entries) {
      if (entry.location && editorRange(entry.location.targetRange).contains(cursor)) return entry;
    }
  }

  const items = entries.map((entry) => ({
    label: entry.label,
    description: `cargo ${entry.args.cargoArgs.join(" ")}`,
    entry,
  }));
  const choice = await vscode.window.showQuickPick(
    items,
    {
      title: "Debug Rust",
      placeHolder: "Choose a Cargo target or test",
      matchOnDescription: true,
    },
    token,
  );
  return choice?.entry;
}

function editorRange(range: Range): vscode.Range {
  return new vscode.Range(
    range.start.line,
    range.start.character,
    range.end.line,
    range.end.character,
  );
}
