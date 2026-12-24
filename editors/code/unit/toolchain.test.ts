import * as assert from "node:assert/strict";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import * as path from "node:path";
import { it } from "node:test";

import { rustTool } from "../src/features/toolchain";
import { mergeEnv } from "../src/utils/environment";

it("uses the launch environment and falls back to the workspace's Cargo home", async (t) => {
  const cwd = await mkdtemp(path.join(tmpdir(), "rust-glancer-tools-"));
  t.after(() => rm(cwd, { recursive: true, force: true }));
  const windows = process.platform === "win32";
  const binary = windows ? "cargo.exe" : "cargo";
  const proxy = path.join(cwd, "home", "bin", binary);
  const userProxy = path.join(cwd, "user", ".cargo", "bin", binary);
  const system = path.join(cwd, "Rust tools;stable", binary);
  for (const file of [proxy, userProxy, system]) {
    await mkdir(path.dirname(file), { recursive: true });
    await writeFile(file, "", { mode: 0o755 });
  }
  const inherited = { PATH: "other", CARGO_HOME: "other" };
  const env = mergeEnv(inherited, {
    [windows ? "Path" : "PATH"]: windows ? `other;"${path.dirname(system)}"` : path.dirname(system),
    [windows ? "Cargo_Home" : "CARGO_HOME"]: "home",
  });
  const launch = mergeEnv(env, { [windows ? "Cargo" : "CARGO"]: "wrapper" });
  assert.equal(await rustTool("cargo", cwd, launch), "wrapper");
  assert.equal(await rustTool("cargo", cwd, env), system);
  assert.equal(await rustTool("cargo", cwd, { ...env, PATH: "" }), proxy);
  const home = { [windows ? "USERPROFILE" : "HOME"]: path.join(cwd, "user") };
  assert.equal(await rustTool("cargo", cwd, home), userProxy);
});
