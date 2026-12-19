import * as assert from "node:assert/strict";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import * as path from "node:path";
import * as vscode from "vscode";

import { EXTENSION_COMMANDS } from "../src/commands";
import { withTimeout, waitFor } from "./async";
import { waitForReadyWorkspace } from "./extension-harness";
import { RendererEditor } from "./renderer-editor";

// The files written by the program tell us exactly which tests ran and which
// version of the implementation Cargo used. Keep all edits in a throwaway crate.
export async function runTargets(projects: vscode.Uri) {
  const root = await mkdtemp(path.join(projects.fsPath, "run example "));
  const config = vscode.workspace.getConfiguration("rust-glancer.run");
  const previousArgs = config.inspect("args")?.globalValue;
  const previousEnv = config.inspect("env")?.globalValue;
  try {
    await mkdir(path.join(root, "src"));
    await mkdir(path.join(root, "examples"));
    await writeFile(
      path.join(root, "Cargo.toml"),
      `[workspace]
[package]
name = "runner"
version = "0.1.0"
edition = "2021"
`,
    );
    const main = path.join(root, "src/main.rs");
    await writeFile(
      main,
      `#[cfg(test)] mod tests;
fn value() -> &'static str { "first" }
fn main() {
    let arg = std::env::args().nth(1).unwrap();
    let env = std::env::var("RUN_VALUE").unwrap();
    std::fs::write("binary", format!("{arg}/{env}")).unwrap();
}
`,
    );
    const tests = path.join(root, "src/tests.rs");
    await writeFile(
      tests,
      `use std::fs::write;
#[test]
fn selected() { write("selected", super::value()).unwrap(); }
#[test]
fn sibling() { write("sibling", super::value()).unwrap(); }
`,
    );
    const example = path.join(root, "examples/wait.rs");
    await writeFile(
      example,
      `fn main() {
    std::fs::write("waiting", "").unwrap();
    std::thread::sleep(std::time::Duration::from_secs(30));
}`,
    );

    const editor = await vscode.window.showTextDocument(vscode.Uri.file(tests));
    await waitForReadyWorkspace(path.basename(root));
    const test = editor.document.positionAt(editor.document.getText().indexOf("fn selected"));
    // A save participant can change how the test must be run. Only a refreshed
    // command includes --ignored and writes the file we check below.
    assert.ok(
      await editor.edit((edit) => edit.insert(editor.document.lineAt(0).range.end, " // edited")),
    );
    editor.selection = new vscode.Selection(test, test);
    const onSave = vscode.workspace.onWillSaveTextDocument((event) => {
      if (event.document === editor.document) {
        event.waitUntil(
          Promise.resolve([vscode.TextEdit.insert(test.translate(-1), "#[ignore] ")]),
        );
      }
    });
    try {
      await runTask({ command: EXTENSION_COMMANDS.runAtCursor, title: "Run at Cursor" });
    } finally {
      onSave.dispose();
    }
    assert.match(await readFile(tests, "utf8"), /#\[ignore\]/);
    assert.equal(await readFile(path.join(root, "selected"), "utf8"), "first");
    assert.ok(!existsSync(path.join(root, "sibling")));

    const implementation = await vscode.window.showTextDocument(vscode.Uri.file(main));
    const offset = implementation.document.getText().indexOf("first");
    const range = new vscode.Range(
      implementation.document.positionAt(offset),
      implementation.document.positionAt(offset + 5),
    );
    assert.ok(await implementation.edit((edit) => edit.replace(range, "edited")));
    // Browsing targets in tests.rs must not save the implementation in main.rs.
    const renderer = await RendererEditor.connect();
    try {
      for (const command of [EXTENSION_COMMANDS.run, EXTENSION_COMMANDS.debug]) {
        const pending = vscode.commands.executeCommand(command, vscode.Uri.file(tests));
        await renderer.waitForQuickPick("test tests::selected");
        await vscode.commands.executeCommand("workbench.action.closeQuickOpen");
        assert.equal(await withTimeout(pending, command), false);
        assert.ok(implementation.document.isDirty, command);
        assert.match(await readFile(main, "utf8"), /"first"/);
      }
    } finally {
      renderer.dispose();
    }

    await runTask({ command: EXTENSION_COMMANDS.rerunLast, title: "Rerun Last" });
    assert.equal(await readFile(path.join(root, "selected"), "utf8"), "edited");

    // The renamed test must not fall back to the whole module or the active binary.
    const editedTests = await vscode.window.showTextDocument(vscode.Uri.file(tests));
    const name = editedTests.document.getWordRangeAtPosition(test.translate(0, 3));
    assert.ok(name);
    assert.ok(await editedTests.edit((edit) => edit.replace(name, "renamed")));
    const repeated = await vscode.commands.executeCommand(EXTENSION_COMMANDS.rerunLast);
    assert.equal(repeated, false);
    assert.ok(!existsSync(path.join(root, "sibling")));

    await runTask(await runAction(editedTests.document, "Run Tests"));
    assert.equal(await readFile(path.join(root, "sibling"), "utf8"), "edited");

    await config.update("args", ["two words"], vscode.ConfigurationTarget.Global);
    await config.update("env", { RUN_VALUE: "with spaces" }, vscode.ConfigurationTarget.Global);
    const binary = await vscode.window.showTextDocument(vscode.Uri.file(main));
    await runTask(await runAction(binary.document, "Run"));
    assert.equal(await readFile(path.join(root, "binary"), "utf8"), "two words/with spaces");

    const program = await vscode.window.showTextDocument(vscode.Uri.file(example));
    await runTask(await runAction(program.document, "Run"), path.join(root, "waiting"));
  } finally {
    await config.update("args", previousArgs, vscode.ConfigurationTarget.Global);
    await config.update("env", previousEnv, vscode.ConfigurationTarget.Global);
    await rm(root, { recursive: true, force: true });
  }
}

async function runAction(document: vscode.TextDocument, title: string): Promise<vscode.Command> {
  const lenses = await vscode.commands.executeCommand<vscode.CodeLens[]>(
    "vscode.executeCodeLensProvider",
    document.uri,
    20,
  );
  const action = lenses.find((lens) => lens.command?.title === `$(play) ${title}`)?.command;
  assert.ok(action, `Expected ${title} in ${document.fileName}`);
  return action;
}

async function runTask(action: vscode.Command, cancelWhenCreated?: string) {
  let ended: vscode.TaskProcessEndEvent | undefined;
  const listener = vscode.tasks.onDidEndTaskProcess((event) => {
    if (event.execution.task.source === "Rust Glancer") ended = event;
  });
  try {
    const started = await withTimeout(
      vscode.commands.executeCommand(action.command, ...(action.arguments ?? [])),
      action.title,
    );
    assert.equal(started, true, action.title);
    if (cancelWhenCreated) {
      await waitFor("example started", () => existsSync(cancelWhenCreated), Boolean);
      const task = vscode.tasks.taskExecutions.find(
        (execution) => execution.task.source === "Rust Glancer",
      );
      assert.ok(task);
      task.terminate();
    }
    const result = await waitFor(action.title, () => ended, Boolean, 20_000);
    assert.ok(result);
    if (cancelWhenCreated) assert.notEqual(result.exitCode, 0);
    else assert.equal(result.exitCode, 0);
  } finally {
    listener.dispose();
  }
}
