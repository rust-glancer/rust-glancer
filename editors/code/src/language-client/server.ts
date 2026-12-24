/**
 * Resolves and launches the rust-glancer language-server process for the window client.
 *
 * This module chooses between explicit settings, test overrides, and PATH, then converts that
 * decision into `vscode-languageclient` server options.
 */
import { spawn, type ChildProcess } from "child_process";
import { existsSync } from "fs";
import * as vscode from "vscode";
import type { ServerOptions } from "vscode-languageclient/node";

import type { ExtensionConfig } from "../config";
import { envKey, mergeEnv } from "../utils/environment";

const SERVER_ENV_OVERRIDE = "__RUST_GLANCER_SERVER";

export interface ResolvedServer {
  readonly command: string;
  readonly args: readonly string[];
  readonly cwd: string;
  readonly env: NodeJS.ProcessEnv;
  readonly source: string;
}

export namespace ResolvedServer {
  export function discover(
    config: ExtensionConfig,
    extensionUri: vscode.Uri,
    workspaceFolder: vscode.WorkspaceFolder,
  ): ResolvedServer {
    if (config.serverPath !== undefined) {
      return executableServer(
        config.serverPath,
        "rust-glancer.server.path",
        config,
        workspaceFolder,
      );
    }

    const envServer = normalizeOptionalString(process.env[SERVER_ENV_OVERRIDE]);
    if (envServer !== undefined) {
      return executableServer(envServer, SERVER_ENV_OVERRIDE, config, workspaceFolder);
    }

    const bundled = bundledServerPath(extensionUri);
    if (bundled !== undefined) {
      return executableServer(bundled, "bundled server", config, workspaceFolder);
    }

    return executableServer("rust-glancer", "PATH", config, workspaceFolder);
  }

  export function options(server: ResolvedServer, output: vscode.LogOutputChannel): ServerOptions {
    return (): Promise<ChildProcess> => {
      output.info(`starting server: ${server.command} ${server.args.join(" ")}`);
      output.info(`server cwd: ${server.cwd}`);
      output.info(`server source: ${server.source}`);

      const child = spawn(server.command, [...server.args], {
        cwd: server.cwd,
        env: server.env,
        stdio: "pipe",
      });

      child.on("spawn", () => {
        output.info(`server process started with pid ${child.pid ?? "unknown"}`);
      });

      child.on("error", (error) => {
        output.error(`server failed to start: ${error.message}`);
        void vscode.window.showErrorMessage(
          `Failed to start rust-glancer language server: ${error.message}`,
        );
      });

      child.on("exit", (code, signal) => {
        output.info(`server exited with code ${code ?? "null"} and signal ${signal ?? "null"}`);
      });

      return Promise.resolve(child);
    };
  }

  export function commandLine(server: ResolvedServer): string {
    return [server.command, ...server.args].join(" ");
  }
}

function bundledServerPath(extensionUri: vscode.Uri): string | undefined {
  const executableName = process.platform === "win32" ? "rust-glancer.exe" : "rust-glancer";
  const bundled = vscode.Uri.joinPath(extensionUri, "server", executableName).fsPath;
  return existsSync(bundled) ? bundled : undefined;
}

function executableServer(
  command: string,
  source: string,
  config: ExtensionConfig,
  workspaceFolder: vscode.WorkspaceFolder,
): ResolvedServer {
  return {
    command,
    args: ["lsp"],
    cwd: workspaceFolder.uri.fsPath,
    env: buildEnv(config),
    source,
  };
}

export function buildEnv(config: ExtensionConfig): NodeJS.ProcessEnv {
  return mergeEnv(process.env, extraEnv(config));
}

/** A VS Code task already inherits its environment. Give it only the overrides. */
export function extraEnv(config: ExtensionConfig): Record<string, string> {
  const env: Record<string, string> = {};
  for (const [key, value] of Object.entries(config.extraEnv)) {
    env[key] = expandEnv(value, env);
  }

  return env;
}

function expandEnv(value: string, env: NodeJS.ProcessEnv): string {
  return value.replace(/\$([A-Za-z_][A-Za-z0-9_]*)|\$\{([^}]+)\}/g, (_, plain, braced) => {
    const key = plain ?? braced;
    return env[envKey(key)] ?? process.env[key] ?? "";
  });
}

function normalizeOptionalString(value: string | undefined): string | undefined {
  if (typeof value !== "string") {
    return undefined;
  }

  const trimmed = value.trim();
  return trimmed.length > 0 ? trimmed : undefined;
}
