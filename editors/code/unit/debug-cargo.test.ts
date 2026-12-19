import * as assert from "node:assert/strict";
import { it } from "node:test";

import { DebugBuild } from "../src/features/debug-cargo";

const target = {
  workspaceRoot: "/my workspace",
  cwd: "/my workspace/app",
  cargoArgs: ["test", "--package", "app", "--test", "api"],
  executableArgs: ["tests::create", "--exact"],
  packageId: "path+file:///my%20workspace/app#0.1.0",
  targetName: "api",
  targetKind: "test",
};

it("builds without running and selects the integration test even when Cargo also builds the app", () => {
  const build = new DebugBuild(target, ["--target-dir", "/custom path"]);
  assert.deepEqual(build.args, [
    "test",
    "--no-run",
    "--package",
    "app",
    "--test",
    "api",
    "--target-dir",
    "/custom path",
    "--message-format=json-render-diagnostics",
  ]);
  const test = {
    reason: "compiler-artifact",
    package_id: target.packageId,
    target: { name: "api", kind: ["test"] },
    profile: { test: true },
    executable: "/custom path/debug/deps/api-1234",
  };
  for (const artifact of [
    { ...test, package_id: "another-package", executable: "/other" },
    { ...test, target: { name: "api", kind: ["bin"] }, executable: "/app" },
    test,
    { ...test, target: { name: "other", kind: ["test"] }, executable: "/different" },
  ]) {
    build.readMessage(JSON.stringify(artifact));
  }
  assert.equal(build.executable(), test.executable);
});

it("refuses to launch a missing or ambiguous binary", () => {
  const build = new DebugBuild(
    { ...target, targetKind: "bin", cargoArgs: ["run", "--bin", "api"] },
    [],
  );
  assert.equal(build.args[0], "build");
  assert.throws(() => build.executable(), /0 matching/);
  for (const executable of ["/debug/api", "/other/api"]) {
    build.readMessage(
      JSON.stringify({
        reason: "compiler-artifact",
        package_id: target.packageId,
        target: { name: "api", kind: ["bin"] },
        profile: { test: false },
        executable,
      }),
    );
  }
  assert.throws(() => build.executable(), /2 matching/);
});
