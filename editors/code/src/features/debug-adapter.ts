import { execFile } from "node:child_process";
import { constants, existsSync } from "node:fs";
import { access } from "node:fs/promises";
import * as path from "node:path";
import { promisify } from "node:util";
import * as vscode from "vscode";

import { DebugConfig } from "../config";
import { rustTool } from "./toolchain";

export const DEBUG_TYPE = "rust-glancer";

// The user's setting can be "auto" or "native". Once we pick an adapter,
// its VS Code type determines which fields and formats it accepts.
type AdapterOptions =
  | {
      type: typeof DEBUG_TYPE | "lldb-dap";
      env: string[];
      initCommands?: string[];
      sourceMap?: [string, string][];
    }
  | {
      type: "lldb";
      env: Record<string, string>;
      sourceLanguages: string[];
      sourceMap?: Record<string, string>;
    }
  | {
      type: "cppdbg" | "cppvsdbg";
      environment: { name: string; value: string }[];
      MIMode?: "lldb";
      sourceFileMap?: Record<string, string>;
    };

type AdapterType = AdapterOptions["type"];

// Order matters when the user has more than one debugger installed.
const adapters = [
  { type: "lldb", extension: "vadimcn.vscode-lldb" },
  { type: "lldb-dap", extension: "llvm-vs-code-extensions.lldb-dap" },
  { type: "cppdbg", extension: "ms-vscode.cpptools" },
] as const;

const run = promisify(execFile);

/** Use an installed extension when available. VS Code can also speak DAP directly
 * to a local lldb-dap, including the one shipped with Xcode. */
export function adapterType(settings: DebugConfig): AdapterType {
  const engine = settings.adapter;
  if (engine === "native" || (engine === "auto" && settings.lldbDapPath)) {
    return DEBUG_TYPE;
  }
  for (const { type, extension } of adapters) {
    if ((engine === "auto" || engine === type) && vscode.extensions.getExtension(extension)) {
      return type === "cppdbg" && process.platform === "win32" ? "cppvsdbg" : type;
    }
  }
  if (engine !== "auto") {
    throw new Error(
      `Install the ${engine} debugger extension or change rust-glancer.debug.adapter.`,
    );
  }
  return DEBUG_TYPE;
}

export async function nativeAdapter(
  session: vscode.DebugSession,
): Promise<vscode.DebugAdapterExecutable> {
  const explicit = DebugConfig.read(session.workspaceFolder).lldbDapPath;
  if (explicit) {
    return new vscode.DebugAdapterExecutable(explicit);
  }
  const binary = process.platform === "win32" ? "lldb-dap.exe" : "lldb-dap";
  for (const dir of (process.env.PATH ?? "").split(path.delimiter)) {
    if (!path.isAbsolute(dir)) continue;
    const program = path.join(dir, binary);
    try {
      await access(program, constants.X_OK);
      return new vscode.DebugAdapterExecutable(program);
    } catch {
      // Try the next PATH entry.
    }
  }
  if (process.platform === "darwin") {
    try {
      const { stdout } = await run("/usr/bin/xcrun", ["--find", "lldb-dap"], { timeout: 5000 });
      return new vscode.DebugAdapterExecutable(stdout.trim());
    } catch {
      // Command Line Tools can be installed without lldb-dap.
    }
  }
  throw new Error(
    "Install CodeLLDB or set rust-glancer.debug.lldbDapPath to an lldb-dap executable.",
  );
}

export function nativeEnvironment(env: Record<string, string>): string[] {
  return Object.entries(env).map(([key, value]) => `${key}=${value}`);
}

export async function adapterOptions(
  type: AdapterType,
  env: Record<string, string>,
  workspaceRoot: string,
  buildEnv: NodeJS.ProcessEnv,
): Promise<AdapterOptions> {
  const { formatter, source } = await rustDebugInfo(workspaceRoot, buildEnv);
  const sourceMap = source ? { [source.from]: source.to } : undefined;

  switch (type) {
    case DEBUG_TYPE:
    case "lldb-dap":
      return {
        type,
        env: nativeEnvironment(env),
        initCommands: formatter
          ? [`command script import ${JSON.stringify(formatter)}`]
          : undefined,
        sourceMap: source ? [[source.from, source.to]] : undefined,
      };
    case "lldb":
      return { type, env, sourceLanguages: ["rust"], sourceMap };
    case "cppdbg":
    case "cppvsdbg":
      return {
        type,
        environment: Object.entries(env).map(([name, value]) => ({ name, value })),
        sourceFileMap: sourceMap,
        MIMode: process.platform === "darwin" ? "lldb" : undefined,
      };
  }
}

interface RustDebugInfo {
  formatter?: string;
  source?: { from: string; to: string };
}

/** Ask rustc from the same directory and environment as Cargo. Two workspaces
 * in the same window can use different toolchains and standard library sources. */
async function rustDebugInfo(cwd: string, env: NodeJS.ProcessEnv): Promise<RustDebugInfo> {
  const opts = { cwd, env, timeout: 5000 };
  try {
    const rustc = await rustTool("rustc", cwd, env);
    const [root, version] = await Promise.all([
      run(rustc, ["--print", "sysroot"], opts),
      run(rustc, ["-vV"], opts),
    ]);
    const rustlib = path.join(root.stdout.trim(), "lib", "rustlib");
    const formatter = path.join(rustlib, "etc", "lldb_lookup.py");

    // Rust records paths such as /rustc/<commit>/library/core/src/lib.rs.
    // With rust-src installed we can open those files on this machine.
    const hash = /^commit-hash: ([a-f0-9]+)/m.exec(version.stdout)?.[1];
    const to = path.join(rustlib, "src", "rust");
    return {
      formatter: existsSync(formatter) ? formatter : undefined,
      source: hash && existsSync(to) ? { from: `/rustc/${hash}`, to } : undefined,
    };
  } catch {
    // The executable is already built. Debugging user code can proceed without rustc.
    return {};
  }
}
