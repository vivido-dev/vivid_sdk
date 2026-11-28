// Verify publication artifacts in an empty offline consumer. No install script runs.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { checkRegistryInstall } from "./test-packed-registry.mjs";

const { values } = parseArgs({ options: {
  from: { type: "string" }, "write-lock": { type: "string" }, "verify-lock": { type: "string" },
  "all-targets": { type: "boolean" }, bun: { type: "boolean" }, deno: { type: "boolean" },
} });
if (values["write-lock"] && values["verify-lock"]) throw new Error("choose one lockfile operation");
const npmCli = process.env.npm_execpath;
if (!npmCli) throw new Error("use npm run test:packed");
const root = fileURLToPath(new URL("../", import.meta.url));
const dir = mkdtempSync(join(tmpdir(), "vivid-packed-"));
function npm(args, cwd) {
  return execFileSync(process.execPath, [npmCli, ...args], { cwd, encoding: "utf8" });
}

try {
  const archives = values.from ? resolve(values.from) : dir;
  const { name, version } = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
  const stem = name.replace(/^@/, "").replace("/", "-");
  const wrapper = { name, version, filename: `${stem}-${version}.tgz` };
  if (!values.from) {
    npm(["run", "pack:native", "--", archives], root);
    const [packed] = JSON.parse(npm(["pack", "--ignore-scripts", "--json", "--pack-destination", archives], root));
    assert.equal(packed.filename, wrapper.filename);
  }
  const missing = join(dir, "missing-addon");
  const consumer = join(dir, "consumer");
  for (const project of [missing, consumer]) {
    mkdirSync(project);
    writeFileSync(join(project, "package.json"), '{"private":true}');
    copyFileSync(join(root, "scripts", "packed-smoke.mjs"), join(project, "smoke.mjs"));
  }
  const install = ["install", "--offline", "--ignore-scripts", "--no-audit", "--no-fund", "--cache", join(dir, "cache")];
  npm([...install, "--omit=optional", join(archives, wrapper.filename)], missing);
  const targetModule = join(missing, "node_modules", name, "dist", "native-target.js");
  const { nativeTarget } = await import(pathToFileURL(targetModule).href);
  const { suffix } = nativeTarget();
  const nativeName = `${stem}-${suffix}-${version}.tgz`;
  assert.throws(() => execFileSync(process.execPath, ["smoke.mjs"], { cwd: missing, stdio: "pipe" }),
    (error) => error.stderr?.toString().includes(`${name}-${suffix}`));
  const unsupported = `Object.defineProperty(process, "arch", {value: "unsupported-test-arch"}); await import("./smoke.mjs");`;
  assert.throws(() => execFileSync(process.execPath, ["--input-type=module", "-e", unsupported],
    { cwd: missing, stdio: "pipe" }),
    (error) => error.stderr?.toString().includes("unsupported Vivid native addon target"));
  npm([...install, join(archives, wrapper.filename), join(archives, nativeName)], consumer);
  execFileSync(process.execPath, ["smoke.mjs"], { cwd: consumer, stdio: "inherit" });
  const addon = { name: `${name}-${suffix}`, filename: nativeName };
  const byName = await checkRegistryInstall(dir, archives, consumer, wrapper, addon, npmCli, {
    writeLock: values["write-lock"], verifyLock: values["verify-lock"], allTargets: values["all-targets"],
  });
  if (values.bun) execFileSync("bun", ["smoke.mjs"], { cwd: byName, stdio: "inherit" });
  if (values.deno) {
    execFileSync("deno", ["run", "--cached-only", "--allow-read", "--allow-env", "--allow-ffi",
      "--allow-net=127.0.0.1", "smoke.mjs"], { cwd: byName, stdio: "inherit" });
  }
} finally {
  rmSync(dir, { recursive: true, force: true });
}
