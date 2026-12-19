/**
 * The server lists both source locations and whole Cargo targets. Only entries
 * with a location get inline actions. The picker can show all of them.
 */
import * as vscode from "vscode";
import type { LocationLink, Range } from "vscode-languageclient/node";

import { EXTENSION_COMMANDS } from "../commands";
import { DebugConfig, RunConfig } from "../config";
import type { LanguageClientSession } from "../language-client/language-client-session";
import type { LanguageClientSlot } from "../language-client/language-client-slot";
import { isRustFile } from "../utils/lsp-utils";

export interface CargoRunnable {
  label: string;
  action: "binary" | "test" | "testModule" | "allTests";
  kind: "cargo";
  location?: LocationLink;
  args: {
    workspaceRoot: string;
    cwd: string;
    cargoArgs: string[];
    executableArgs: string[];
    packageId: string;
    targetName: string;
    targetKind: string;
  };
}

// The same source file can belong to several Cargo targets. Remember which
// one was chosen, but always ask the server for fresh arguments before launch.
export interface RunnableId {
  label: string;
  packageId: string;
  targetKind: string;
  targetName: string;
}

export interface RunnableRequest {
  uri?: vscode.Uri;
  runnable?: string | RunnableId;
  atCursor?: boolean;
}

export function runnableId(target: CargoRunnable): RunnableId {
  const { packageId, targetKind, targetName } = target.args;
  return { label: target.label, packageId, targetKind, targetName };
}

const runTitles = {
  binary: "Run",
  test: "Run Test",
  testModule: "Run Tests",
  allTests: "Run Tests",
};

export function registerRunnableLenses(
  session: LanguageClientSession,
  refresh: vscode.EventEmitter<void>,
  log: vscode.LogOutputChannel,
): vscode.Disposable {
  const provider: vscode.CodeLensProvider = {
    onDidChangeCodeLenses: refresh.event,
    async provideCodeLenses(document, token) {
      if (!session.isRunning()) return [];
      const run = RunConfig.read(document).codeLens;
      const debug = DebugConfig.read(document).codeLens;
      if (!run && !debug) return [];

      try {
        const entries = await session.runnables(document, token);
        if (token.isCancellationRequested) return [];

        const lenses: vscode.CodeLens[] = [];
        for (const target of entries) {
          if (!target.location) continue;
          const range = editorRange(target.location.targetSelectionRange);
          const args = [document.uri, runnableId(target)];
          if (run) {
            lenses.push(
              new vscode.CodeLens(range, {
                title: `$(play) ${runTitles[target.action]}`,
                tooltip: `Run: ${target.label}`,
                command: EXTENSION_COMMANDS.run,
                arguments: args,
              }),
            );
          }
          if (debug) {
            lenses.push(
              new vscode.CodeLens(range, {
                title: "$(debug-alt) Debug",
                tooltip: `Debug: ${target.label}`,
                command: EXTENSION_COMMANDS.debug,
                arguments: args,
              }),
            );
          }
        }
        return lenses;
      } catch (error) {
        if (!token.isCancellationRequested && !(error instanceof vscode.CancellationError)) {
          log.warn(`Could not load Rust actions: ${String(error)}`);
        }
        return [];
      }
    },
  };

  return vscode.Disposable.from(
    vscode.workspace.onDidChangeConfiguration((event) => {
      if (
        event.affectsConfiguration("rust-glancer.run.codeLens") ||
        event.affectsConfiguration("rust-glancer.debug.codeLens")
      ) {
        refresh.fire();
      }
    }),
    // A saved child file may add or remove a test action on `mod child;`.
    vscode.workspace.onDidSaveTextDocument((document) => {
      if (isRustFile(document)) refresh.fire();
    }),
    vscode.languages.registerCodeLensProvider({ scheme: "file", language: "rust" }, provider),
  );
}

export function checkWorkspaceTrust(): void {
  if (!vscode.workspace.isTrusted) {
    throw new Error("Trust this workspace before running Rust code.");
  }
}

/** Resolve a command, inline action or saved launch against the source Cargo will see. */
export async function selectRunnable(
  slot: LanguageClientSlot,
  action: "Run" | "Debug",
  request: RunnableRequest,
  token?: vscode.CancellationToken,
): Promise<{ document: vscode.TextDocument; target: CargoRunnable } | undefined> {
  const editor = vscode.window.activeTextEditor;
  const document = request.uri
    ? await vscode.workspace.openTextDocument(request.uri)
    : editor?.document;
  if (!document || !isRustFile(document)) throw new Error("Open a Rust file to choose a target.");

  const session = slot.current();
  if (!session?.isRunning()) throw new Error("Start the Rust Glancer server first.");

  // Browse unsaved code first. Cancelling the picker must leave every editor untouched.
  let selected = request.runnable;
  if (selected === undefined) {
    const cursor =
      request.atCursor && editor?.document === document ? editor.selection.active : undefined;
    const entries = await session.runnables(document, token);
    if (token?.isCancellationRequested) return undefined;
    if (entries.length === 0) throw new Error("No Cargo targets found for this file.");

    const atCursor = cursor && targetAtCursor(entries, cursor);
    const choice = atCursor ?? (await pickRunnable(entries, action, token));
    if (!choice || token?.isCancellationRequested) return undefined;
    selected = runnableId(choice);
  }

  // A test can live in a different file from the implementation just edited.
  const folder = vscode.workspace.getWorkspaceFolder(document.uri);
  for (const file of vscode.workspace.textDocuments) {
    if (!file.isDirty || !isRustFile(file)) continue;
    const sameFolder =
      folder && vscode.workspace.getWorkspaceFolder(file.uri)?.index === folder.index;
    if (file !== document && !sameFolder) continue;
    if (token?.isCancellationRequested || !(await file.save())) return undefined;
  }

  // A save can change test attributes or module membership. Resolve the same
  // target again, even if the cursor now points at a different test.
  const entries = await session.runnables(document, token);
  if (token?.isCancellationRequested) return undefined;

  // launch.json uses a label. Inline actions and repeats also identify the Cargo target.
  const label = typeof selected === "string" ? selected : selected.label;
  const target = entries.find((entry) => {
    if (entry.label !== label) return false;
    if (typeof selected === "string") return true;
    const { packageId, targetKind, targetName } = entry.args;
    return (
      packageId === selected.packageId &&
      targetName === selected.targetName &&
      targetKind === selected.targetKind
    );
  });
  if (!target) throw new Error(`Cargo target "${label}" is no longer available in this file.`);
  return { document, target };
}

async function pickRunnable(
  entries: CargoRunnable[],
  action: "Run" | "Debug",
  token?: vscode.CancellationToken,
): Promise<CargoRunnable | undefined> {
  const items = entries.map((entry) => ({
    label: entry.label,
    description: `cargo ${entry.args.cargoArgs.join(" ")}`,
    entry,
  }));
  const choice = await vscode.window.showQuickPick(
    items,
    {
      title: `${action} Rust`,
      placeHolder: "Choose a Cargo target or test",
      matchOnDescription: true,
    },
    token,
  );
  return choice?.entry;
}

// Inside a test, the file and several nested modules can also contain the cursor.
function targetAtCursor(
  entries: CargoRunnable[],
  cursor: vscode.Position,
): CargoRunnable | undefined {
  let closest: CargoRunnable | undefined;
  let enclosing: vscode.Range | undefined;
  for (const entry of entries) {
    if (!entry.location) continue;
    const range = editorRange(entry.location.targetRange);
    if (!range.contains(cursor)) continue;
    if (enclosing && (!enclosing.contains(range) || enclosing.isEqual(range))) continue;
    closest = entry;
    enclosing = range;
  }
  return closest;
}

function editorRange(range: Range): vscode.Range {
  return new vscode.Range(
    range.start.line,
    range.start.character,
    range.end.line,
    range.end.character,
  );
}
