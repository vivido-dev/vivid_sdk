// Verify publication artifacts in an empty offline consumer. No install script runs.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { nativeTarget } from "../dist/native-target.js";

assert.deepEqual(nativeTarget("linux", "x64", () => ({ header: { glibcVersionRuntime: "2.39" } })),
  { suffix: "linux-x64-gnu", libc: "glibc" });
assert.deepEqual(nativeTarget("linux", "arm64", () => ({ sharedObjects: ["/lib/ld-musl-aarch64.so.1"] })),
  { suffix: "linux-arm64-musl", libc: "musl" });
assert.throws(() => nativeTarget("linux", "arm64", () => ({})), /cannot determine Linux libc/);

const npmCli = process.env.npm_execpath;
if (!npmCli) throw new Error("use npm run test:packed");
const root = fileURLToPath(new URL("../", import.meta.url));
const dir = mkdtempSync(join(tmpdir(), "vivid-packed-"));
function npm(args, cwd) {
  return execFileSync(process.execPath, [npmCli, ...args], { cwd, encoding: "utf8" });
}

try {
  npm(["run", "pack:native", "--", dir], root);
  const [wrapper] = JSON.parse(npm(["pack", "--ignore-scripts", "--json", "--pack-destination", dir], root));
  const nativeName = `vivido-vivid-sdk-${nativeTarget().suffix}-${wrapper.version}.tgz`;
  const consumer = join(dir, "consumer");
  mkdirSync(consumer);
  writeFileSync(join(consumer, "package.json"), '{"private":true}');
  copyFileSync(join(root, "scripts", "packed-smoke.mjs"), join(consumer, "smoke.mjs"));
  const install = ["install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund", "--cache", join(dir, "cache")];
  npm([...install, "--omit=optional", join(dir, wrapper.filename)], consumer);
  assert.throws(() => execFileSync(process.execPath, ["smoke.mjs"], { cwd: consumer, stdio: "pipe" }),
    (error) => error.stderr?.toString().includes(`@vivido/vivid-sdk-${nativeTarget().suffix}`));
  const unsupported = `Object.defineProperty(process, "arch", {value: "unsupported-test-arch"}); await import("./smoke.mjs");`;
  assert.throws(() => execFileSync(process.execPath, ["--input-type=module", "-e", unsupported],
    { cwd: consumer, stdio: "pipe" }),
    (error) => error.stderr?.toString().includes("unsupported Vivid native addon target"));
  npm([...install, join(dir, nativeName)], consumer);
  execFileSync(process.execPath, ["smoke.mjs"], { cwd: consumer, stdio: "inherit" });
} finally {
  rmSync(dir, { recursive: true, force: true });
}
