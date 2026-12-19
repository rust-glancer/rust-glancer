/**
 * Owns one started VS Code language-client session.
 *
 * A session has immutable startup details: server command, cwd, initialization options, and
 * workspace folder list. Restarting creates a new session rather than mutating this one.
 */
import { setTimeout as delay } from "node:timers/promises";
import * as vscode from "vscode";
import {
  ExecuteCommandRequest,
  LanguageClient,
  LSPErrorCodes,
  ResponseError,
  State,
  type LanguageClientOptions,
} from "vscode-languageclient/node";

import { RUNNABLES_REQUEST, SERVER_COMMANDS, SERVER_NOTIFICATIONS } from "../commands";
import { ExtensionConfig } from "../config";
import type { CargoRunnable } from "../features/debug-cargo";
import { registerDebugLenses } from "../features/debug-target";
import { hoverMiddleware } from "../features/hover-actions";
import {
  ClientStatus,
  type ActiveWorkspaceState,
  type ClientStatusSnapshot,
} from "../status/client-status";
import { StatusView } from "../status/status-view";
import { ResolvedServer } from "./server";

export interface LanguageClientSessionSnapshot extends ClientStatusSnapshot {
  readonly workspaceRoot: string;
  readonly workspaceUri: string;
  readonly hasClient: boolean;
}

export class LanguageClientSession implements vscode.Disposable {
  private client: LanguageClient | undefined;
  private clientState: vscode.Disposable | undefined;
  private readonly clientStatus: ClientStatus;

  public constructor(
    private readonly extensionLog: vscode.LogOutputChannel,
    private readonly serverOutput: vscode.OutputChannel,
    status: StatusView,
    private readonly extensionUri: vscode.Uri,
    private readonly workspaceFolder: vscode.WorkspaceFolder,
  ) {
    this.clientStatus = new ClientStatus(status);
  }

  public workspaceKey(): string {
    return this.workspaceFolder.uri.toString();
  }

  public workspaceRoot(): string {
    return this.workspaceFolder.uri.fsPath;
  }

  public isRunning(): boolean {
    return this.client !== undefined && this.clientStatus.isRunning();
  }

  public async start(): Promise<boolean> {
    if (this.client !== undefined) {
      return this.clientStatus.isRunning();
    }

    const config = ExtensionConfig.read();
    const server = ResolvedServer.discover(config, this.extensionUri, this.workspaceFolder);
    const statusDetails = {
      workspaceRoot: this.workspaceFolder.uri.fsPath,
      serverCommand: ResolvedServer.commandLine(server),
      serverSource: server.source,
    };

    this.extensionLog.info(`workspace root: ${this.workspaceFolder.uri.fsPath}`);
    this.extensionLog.info(`server command: ${statusDetails.serverCommand}`);
    this.extensionLog.info(`server source: ${statusDetails.serverSource}`);
    this.clientStatus.starting(statusDetails);

    const clientOptions: LanguageClientOptions = {
      documentSelector: [{ scheme: "file", language: "rust" }],
      diagnosticCollectionName: "rust-glancer",
      outputChannel: this.serverOutput,
      initializationOptions: {
        cfg: config.cfg,
        diagnostics: config.diagnostics,
        inlayHints: config.inlayHints,
        cargo: config.cargo,
        procMacros: config.procMacros,
      },
      middleware: this.middleware(),
    };

    const client = new LanguageClient(
      "rust-glancer",
      "Rust Glancer",
      ResolvedServer.options(server, this.extensionLog),
      clientOptions,
    );

    this.client = client;
    // VS Code can ask for the Debug actions before indexing finishes. Request
    // them again on readiness and drop the provider when this client stops.
    const refreshLenses = new vscode.EventEmitter<void>();
    this.clientState = vscode.Disposable.from(
      refreshLenses,
      registerDebugLenses(this, refreshLenses, this.extensionLog),
      client.onDidChangeState((event) => {
        switch (event.newState) {
          case State.Starting:
            this.clientStatus.starting(statusDetails);
            break;
          case State.Running:
            this.clientStatus.ready(statusDetails);
            refreshLenses.fire();
            break;
          case State.Stopped:
            if (this.client === client) {
              this.clientStatus.stopped("language client stopped", statusDetails);
            }
            break;
        }
      }),
      client.onNotification(SERVER_NOTIFICATIONS.activeWorkspaceChanged, (params) => {
        const status = params as ActiveWorkspaceChangedParams;
        this.clientStatus.activeWorkspace(status.root, status.state, status.message);
        if (status.state === "ready") refreshLenses.fire();
      }),
    );

    try {
      await client.start();
      this.clientStatus.ready(statusDetails);
      this.extensionLog.info("rust-glancer client started");
    } catch (error) {
      this.client = undefined;
      this.clientState?.dispose();
      this.clientState = undefined;
      this.clientStatus.failed(String(error), statusDetails);
      this.extensionLog.error(`rust-glancer client failed to start: ${String(error)}`);
      void vscode.window.showErrorMessage(
        "Rust Glancer failed to start. Check the Rust Glancer output for details.",
      );
      return false;
    }

    return true;
  }

  public async runnables(
    document: vscode.TextDocument,
    token?: vscode.CancellationToken,
  ): Promise<CargoRunnable[]> {
    const client = this.client;
    if (!client?.isRunning()) throw new Error("Rust Glancer is not running.");
    const params = {
      textDocument: client.code2ProtocolConverter.asTextDocumentIdentifier(document),
    };

    // Opening a file can race with indexing or an edit. A ready workspace won't
    // announce itself again for every change, so VS Code may only ask once.
    const deadline = Date.now() + 10_000;
    let retryMs = 100;
    while (client === this.client && client.isRunning() && !token?.isCancellationRequested) {
      try {
        return await client.sendRequest<CargoRunnable[]>(RUNNABLES_REQUEST, params, token);
      } catch (error) {
        if (!(error instanceof ResponseError && error.code === LSPErrorCodes.ContentModified)) {
          throw error;
        }
        if (Date.now() >= deadline) {
          throw new Error(
            "Rust Glancer is still indexing. Try debugging again when the workspace is ready.",
            { cause: error },
          );
        }
        await delay(retryMs);
        retryMs = Math.min(1000, retryMs * 2);
      }
    }
    throw new vscode.CancellationError();
  }

  public async reindexWorkspace(): Promise<void> {
    const client = this.client;
    if (!this.clientStatus.isRunning() || client === undefined) {
      void vscode.window.showWarningMessage("Rust Glancer is not running.");
      return;
    }

    this.extensionLog.info("reindexing rust-glancer active workspace");
    this.clientStatus.indexing();

    try {
      await client.sendRequest(ExecuteCommandRequest.type, {
        command: SERVER_COMMANDS.reindexWorkspace,
        arguments: [],
      });
      this.extensionLog.info("rust-glancer active workspace reindex finished");
      this.refreshStatus();
    } catch (error) {
      this.extensionLog.error(`rust-glancer active workspace reindex failed: ${String(error)}`);
      this.clientStatus.operationFailed(`reindex failed: ${String(error)}`);
      void vscode.window.showErrorMessage(
        "Rust Glancer failed to reindex the workspace. Check the Rust Glancer output for details.",
      );
    }
  }

  public async stop(): Promise<void> {
    const client = this.client;
    this.client = undefined;
    this.clientState?.dispose();
    this.clientState = undefined;

    if (client !== undefined) {
      await client.stop();
      this.extensionLog.info("rust-glancer client stopped");
    }

    this.clientStatus.stopped("not running");
  }

  public refreshStatus(): void {
    this.clientStatus.refresh();
  }

  public snapshot(): LanguageClientSessionSnapshot {
    const status = this.clientStatus.snapshot();
    return {
      workspaceRoot: this.workspaceRoot(),
      workspaceUri: this.workspaceKey(),
      hasClient: this.client !== undefined,
      ...status,
    };
  }

  public dispose(): void {
    void this.stop();
  }

  private middleware(): LanguageClientOptions["middleware"] {
    return {
      ...hoverMiddleware(() => this.client, this.extensionLog),
      handleWorkDoneProgress: (token, params, next) => {
        this.clientStatus.handleWorkDoneProgress(token, params);
        next(token, params);
      },
    };
  }
}

interface ActiveWorkspaceChangedParams {
  readonly root: string;
  readonly state: ActiveWorkspaceState;
  readonly message?: string;
}
