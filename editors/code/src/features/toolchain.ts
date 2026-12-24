import { access, constants, stat } from "node:fs/promises";
import { homedir } from "node:os";
import * as path from "node:path";

/** Run and Debug launch tools themselves. Use the same search order as the server,
 * with the environment of the selected launch. */
export async function rustTool(
  name: "cargo" | "rustc",
  cwd: string,
  env: NodeJS.ProcessEnv,
): Promise<string> {
  const override = env[name.toUpperCase()];
  if (override) return override;

  const windows = process.platform === "win32";
  const binary = windows ? `${name}.exe` : name;
  const searchPath = env.PATH ?? "";
  // Windows quotes are part of PATH syntax. A quoted directory can contain a semicolon.
  const dirs = windows
    ? (searchPath.match(/(?:[^";]|"[^"]*")+/g) ?? []).map((dir) => dir.replaceAll('"', ""))
    : searchPath.split(path.delimiter);
  const home = windows ? env.USERPROFILE : env.HOME;
  const cargoHome = env.CARGO_HOME || path.join(home || homedir(), ".cargo");
  dirs.push(path.join(cargoHome, "bin"));
  for (const dir of dirs) {
    if (!dir) continue;
    const candidate = path.resolve(cwd, dir, binary);
    try {
      if (!(await stat(candidate)).isFile()) continue;
      if (!windows) await access(candidate, constants.X_OK);
      return candidate;
    } catch {
      // Missing or inaccessible. Try the next directory.
    }
  }
  return name;
}
