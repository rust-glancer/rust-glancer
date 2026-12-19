import { spawn } from "node:child_process";
import { createInterface } from "node:readline";
import type { LocationLink } from "vscode-languageclient/node";

export interface CargoRunnable {
  label: string;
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

/** Cargo may also produce binaries needed by an integration test. Only accept the requested
 * package, target and profile, even if there was just one executable in the output. */
export class DebugBuild {
  private readonly executables = new Set<string>();
  public readonly args: string[];

  public constructor(
    private readonly target: CargoRunnable["args"],
    extraArgs: string[],
  ) {
    const [command, ...args] = target.cargoArgs;
    if (command !== "run" && command !== "test") {
      throw new Error(`Unsupported Cargo command: ${command}`);
    }
    const build = command === "run" ? ["build"] : ["test", "--no-run"];
    this.args = [...build, ...args, ...extraArgs, "--message-format=json-render-diagnostics"];
  }

  public readMessage(line: string): void {
    let message;
    try {
      message = JSON.parse(line);
    } catch {
      return; // A toolchain wrapper may also print plain text.
    }

    const kind = this.target.targetKind;
    const kinds: string[] = message?.target?.kind ?? [];
    if (
      message?.reason === "compiler-artifact" &&
      typeof message.executable === "string" &&
      message.package_id === this.target.packageId &&
      message.target?.name === this.target.targetName &&
      (kinds.includes(kind) ||
        (kind === "lib" && kinds.some((k) => k === "rlib" || k === "dylib"))) &&
      message.profile?.test === (this.target.cargoArgs[0] === "test")
    ) {
      this.executables.add(message.executable);
    }
  }

  public executable(): string {
    if (this.executables.size !== 1) {
      throw new Error(
        `Cargo reported ${this.executables.size} matching executables for ${this.target.targetName}. Expected one.`,
      );
    }
    return [...this.executables][0];
  }

  /** Stream the artifacts. A large workspace can easily exceed execFile's output limit. */
  public async run(
    env: NodeJS.ProcessEnv,
    signal: AbortSignal,
    log: (text: string) => void,
  ): Promise<string> {
    signal.throwIfAborted();
    const cargo = env.CARGO || "cargo";
    log(`> ${cargo} ${this.args.join(" ")}\n`);
    const child = spawn(cargo, this.args, {
      cwd: this.target.workspaceRoot,
      env,
      signal,
      stdio: ["ignore", "pipe", "pipe"],
    });
    child.stderr.setEncoding("utf8").on("data", log);
    const lines = createInterface({ input: child.stdout });
    lines.on("line", (line) => this.readMessage(line));
    const status = await new Promise<number | null>((resolve, reject) => {
      child.once("error", reject);
      child.once("close", resolve);
    });
    signal.throwIfAborted();
    if (status !== 0) {
      throw new Error("Cargo build failed. See Rust Glancer Debug for details.");
    }
    return this.executable();
  }
}
