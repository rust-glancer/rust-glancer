import * as assert from "node:assert/strict";
import { execFile } from "node:child_process";
import * as path from "node:path";
import { promisify } from "node:util";
import * as vscode from "vscode";

import { EXTENSION_COMMANDS } from "../src/commands";
import { waitFor, withTimeout } from "./async";

export async function debugTest(document: vscode.TextDocument): Promise<void> {
  const all = await withTimeout(
    vscode.commands.executeCommand<vscode.CodeLens[]>(
      "vscode.executeCodeLensProvider",
      document.uri,
      10,
    ),
    "Rust debug lenses",
    15_000,
  );
  const lenses = all.filter((lens) => lens.command?.command === EXTENSION_COMMANDS.debug);
  const names = lenses.map((lens) => document.getText(lens.range));
  assert.deepEqual(names.sort(), ["adds_numbers", "appends_character", "tests"]);
  const runs = all.filter((lens) => lens.command?.command === EXTENSION_COMMANDS.run);
  assert.deepEqual(runs.map((lens) => document.getText(lens.range)).sort(), names);
  const action = lenses.find((lens) => document.getText(lens.range) === "adds_numbers")?.command;
  assert.ok(action);

  if (process.env.RUST_GLANCER_TEST_DEBUG) {
    await checkDebugSession(document, action);
  }
  await checkLaunchConfigurations(document, action);
}

// CI usually cannot trace child processes. Stop just before VS Code starts the
// adapter and run the exact executable it would have launched.
async function checkLaunchConfigurations(document: vscode.TextDocument, action: vscode.Command) {
  async function interceptLaunch(start: () => Thenable<unknown>) {
    let launch: vscode.DebugConfiguration | undefined;
    const intercept = vscode.debug.registerDebugConfigurationProvider("rust-glancer", {
      resolveDebugConfigurationWithSubstitutedVariables(_, config) {
        launch = config;
        return undefined;
      },
    });
    try {
      await withTimeout(start(), "resolve debug configuration", 20_000);
      return launch;
    } finally {
      intercept.dispose();
    }
  }

  const test = await interceptLaunch(() =>
    vscode.commands.executeCommand(action.command, ...(action.arguments ?? [])),
  );
  assert.ok(test);
  const { stdout } = await promisify(execFile)(test.program, test.args, {
    cwd: test.cwd,
    timeout: 10_000,
  });
  assert.match(stdout, /test tests::adds_numbers \.\.\. ok/);
  assert.doesNotMatch(stdout, /tests::appends_character/);

  // At the cursor both the test and its enclosing module match. Pick the test.
  const editor = await vscode.window.showTextDocument(document);
  const cursor = document.positionAt(document.getText().indexOf("fn adds_numbers"));
  editor.selection = new vscode.Selection(cursor, cursor);
  const atCursor = await interceptLaunch(() =>
    vscode.commands.executeCommand(EXTENSION_COMMANDS.debugAtCursor),
  );
  assert.ok(atCursor);
  assert.deepEqual(atCursor.args, test.args);

  // A saved configuration may point into another Cargo workspace. VS Code
  // should receive the user's launch options and the newly built binary.
  const folder = vscode.workspace.getWorkspaceFolder(document.uri);
  assert.ok(folder);
  const target = vscode.Uri.joinPath(folder.uri, "moderate_crate", "target", "debug launch");
  const cli = await interceptLaunch(() =>
    vscode.debug.startDebugging(folder, {
      name: "Debug the CLI",
      type: "rust-glancer",
      request: "launch",
      sourceFile: "${workspaceFolder}/moderate_crate/src/main.rs",
      runnable: "run bin moderate_crate",
      cargoArgs: ["--target-dir", "${workspaceFolder}/moderate_crate/target/debug launch"],
      env: { FIXTURE_ROOT: "${workspaceFolder}" },
      args: ["one two"],
      cwd: "${workspaceFolder}",
    }),
  );
  assert.ok(cli);
  assert.equal(cli.name, "Debug the CLI");
  // VS Code and Cargo can disagree on drive letter casing on Windows.
  assert.equal(path.relative(folder.uri.fsPath, cli.cwd), "");
  const program = path.relative(target.fsPath, cli.program);
  assert.ok(!path.isAbsolute(program) && !program.startsWith(`..${path.sep}`), cli.program);
  const root = cli.env.find((value: string) => value.startsWith("FIXTURE_ROOT="));
  assert.ok(root);
  assert.equal(path.relative(folder.uri.fsPath, root.slice("FIXTURE_ROOT=".length)), "");
  const binary = await promisify(execFile)(cli.program, cli.args, {
    cwd: cli.cwd,
    timeout: 10_000,
  });
  assert.match(binary.stdout, /note=#1: one two/);

  // All intercepted launches were cancelled, including the CLI in a different crate.
  // Only the optional real debugger session should have set Debug Last.
  const main = vscode.Uri.joinPath(folder.uri, "moderate_crate", "src", "main.rs");
  await vscode.window.showTextDocument(main);
  const repeated = await interceptLaunch(() =>
    vscode.commands.executeCommand(EXTENSION_COMMANDS.debugLast),
  );
  if (process.env.RUST_GLANCER_TEST_DEBUG) {
    assert.ok(repeated);
    assert.equal(repeated.program, test.program);
    assert.deepEqual(repeated.args, test.args);
  } else {
    assert.equal(repeated, undefined);
  }
}

async function checkDebugSession(document: vscode.TextDocument, action: vscode.Command) {
  const line = document.positionAt(document.getText().indexOf("left + right")).line;
  const breakpoint = new vscode.SourceBreakpoint(
    new vscode.Location(document.uri, new vscode.Position(line, 0)),
  );
  // A step request can return while the program is still running and VS Code
  // can still have the old frame selected. Wait for the adapter's next stop.
  let stopReason: string | undefined;
  let exitCode: number | undefined;
  const tracker = vscode.debug.registerDebugAdapterTrackerFactory("*", {
    createDebugAdapterTracker: () => ({
      onDidSendMessage(message) {
        if (message.event === "stopped") stopReason = message.body.reason;
        if (message.event === "exited") exitCode = message.body.exitCode;
      },
    }),
  });
  vscode.debug.addBreakpoints([breakpoint]);
  try {
    const started = await withTimeout(
      vscode.commands.executeCommand(action.command, ...(action.arguments ?? [])),
      "launch the Rust test",
      20_000,
    );
    assert.equal(started, true);
    const frame = await waitFor(
      "stop at add_two_numbers",
      () => vscode.debug.activeStackItem,
      (item) => !!item && "frameId" in item,
    );
    assert.ok(frame && "frameId" in frame);
    assert.equal(stopReason, "breakpoint");
    const { session, threadId, frameId } = frame;
    const { stackFrames } = await session.customRequest("stackTrace", { threadId });
    assert.equal(stackFrames[0].line, line + 1);
    assert.ok(stackFrames.some((f: { name: string }) => f.name.includes("adds_numbers")));
    const { scopes } = await session.customRequest("scopes", { frameId });
    const { variables } = await session.customRequest("variables", {
      variablesReference: scopes[0].variablesReference,
    });
    assert.equal(variables.find((v: { name: string }) => v.name === "left")?.value, "2");

    await session.customRequest("stepOut", { threadId });
    await waitFor(
      "step back to adds_numbers",
      () => stopReason,
      (reason) => reason === "step",
    );
    const caller = await session.customRequest("stackTrace", { threadId, levels: 1 });
    assert.match(caller.stackFrames[0].name, /adds_numbers/);
    await session.customRequest("continue", { threadId });
    await waitFor(
      "test exits",
      () => vscode.debug.activeDebugSession,
      (active) => !active,
    );
    assert.equal(exitCode, 0);
  } finally {
    tracker.dispose();
    vscode.debug.removeBreakpoints([breakpoint]);
    if (vscode.debug.activeDebugSession)
      await vscode.debug.stopDebugging(vscode.debug.activeDebugSession);
  }
}
