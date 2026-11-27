// Build the matching native addon and TypeScript wrapper before running this script.
import { execFileSync } from "node:child_process";
import { copyFileSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { createRequire } from "node:module";
import { nativeTarget } from "../dist/native-target.js";

if (!process.argv[2]) throw new Error("usage: npm run pack:native -- OUTPUT_DIRECTORY");
const out = resolve(process.argv[2]);
const root = fileURLToPath(new URL("../", import.meta.url));
const manifest = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));
const target = nativeTarget();
const name = `${manifest.name}-${target.suffix}`;
if (manifest.optionalDependencies[name] !== manifest.version) {
  throw new Error(`missing matching optional dependency ${name}@${manifest.version}`);
}
const binary = "vivid_sdk_node.node";
const source = join(root, "node-bindings", binary);
// Verify that the candidate is loadable on the target whose label it will carry.
createRequire(import.meta.url)(source).constantTable();
const stage = mkdtempSync(join(tmpdir(), "vivid-addon-"));
try {
  writeFileSync(join(stage, "package.json"), JSON.stringify({
    name, version: manifest.version, license: manifest.license, repository: manifest.repository,
    os: [process.platform], cpu: [process.arch], ...(target.libc && { libc: [target.libc] }),
    main: binary, files: [binary, "LICENSE"],
  }, null, 2));
  copyFileSync(source, join(stage, binary));
  copyFileSync(join(root, "LICENSE"), join(stage, "LICENSE"));
  const npmCli = process.env.npm_execpath;
  if (!npmCli) throw new Error("run the pack:native npm script");
  execFileSync(process.execPath, [npmCli, "pack", "--ignore-scripts", "--pack-destination", out],
    { cwd: stage, stdio: "inherit" });
} finally {
  rmSync(stage, { recursive: true, force: true });
}
