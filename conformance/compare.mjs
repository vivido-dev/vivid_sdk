// Compare language reports and assert independent fixture expectations.

import { existsSync } from "node:fs";
import { resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { strict as assert } from "node:assert";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));

/** Run one producer command and return its parsed report. */
function report(label, command, args, env = {}) {
  const result = spawnSync(command, args, {
    cwd: root,
    encoding: "utf8",
    env: { ...process.env, ...env },
    timeout: 120_000,
  });
  if (result.status !== 0) {
    process.stderr.write(`${label} failed (${result.status}): ${result.error?.message ?? ""}\n${result.stderr}\n`);
    process.exit(1);
  }
  const parsed = JSON.parse(result.stdout.slice(result.stdout.indexOf("{")));
  return { label, parsed };
}

/** Agreement alone cannot detect a bug shared by every implementation. */
export function validateReport(report) {
  assert.deepEqual(Object.keys(report).sort(), ["constants", "input", "playback", "raster", "validation"]);
  assert.equal(report.raster.afterClose, 0);
  assert.deepEqual(report.input, {enabled:1, classes:1, reset:[1,1,1,1,1,1], disabled:0, disabledClasses:0});
  assert.deepEqual(report.playback, {mode:2, firstId:"9007199254740993", firstGeneration:1, staleEpochRejected:true,
    epoch:1, recoveredGeneration:2, recoveredId:"9007199254740994"});
  assert.equal(report.raster.retained, true);
  assert.equal(report.raster.layers, 1);
  assert.equal(report.raster.skipped, 0);
  assert.equal(report.raster.contentKind, "raster");
  assert.deepEqual(report.raster.pixels, [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]);
  assert.ok(Object.keys(report.constants).length > 90, "constant table is incomplete");
  // 48 kHz * 20 ms * one channel * two bytes per sample (audio-input-v1).
  assert.equal(report.constants.MIC_PACKET_US, 20_000);
  assert.equal(report.constants.MIC_PACKET_BYTES, 1920);
  assert.deepEqual(report.validation, { zeroRasterWidth: true, oversizedRasterWidth: true });
}

export function validateLiveReport(report) {
  assert.deepEqual(report, {
    lease: {id:"9007199254740993", sameSession:true, generations:[0,1], staleRejected:true},
    // One 4 KiB FILE_DATA body contains a 16-byte prefix. The next record has no credit.
    fileDrop: {afterWithdraw:2, binding:1, transfer:17, offset:0, received:4080, state:5, committedOffset:0}
  });
}

export function compareReports(reports, validate = validateReport) {
  assert.ok(reports.length >= 2, "need at least two language reports");
  for (const report of reports) validate(report.parsed);
  for (const other of reports.slice(1)) {
    assert.deepEqual(other.parsed, reports[0].parsed,
      `${other.label} differs from ${reports[0].label}`);
  }
}

function examples() {
  const directory = process.env.VIVID_CONFORMANCE_BIN_DIR;
  if (directory) {
    const binaries = {};
    const suffix = process.platform === "win32" ? ".exe" : "";
    for (const name of ["conformance", "conformance-input-host"]) {
      const path = resolve(directory, name + suffix);
      if (!existsSync(path)) throw new Error(`missing conformance executable: ${path}`);
      binaries[name] = path;
    }
    return binaries;
  }
  const build = spawnSync("cargo", ["build", "--quiet", "--message-format=json", "--features", "testing",
    "--example", "conformance", "--example", "conformance-input-host"], { cwd: root, encoding: "utf8", timeout: 300000 });
  if (build.status !== 0) throw new Error(build.stderr || build.error?.message || "cannot build conformance host");
  const artifacts = build.stdout.trim().split("\n").filter(Boolean).map(line => JSON.parse(line));
  return Object.fromEntries(artifacts.filter(a => a.executable).map(a => [a.target.name, a.executable]));
}

function main() {
  const binaries = examples();
  const host = binaries["conformance-input-host"];
  const python = process.env.VIVID_CONFORMANCE_PYTHON ?? "uv";
  const pythonArgs = process.env.VIVID_CONFORMANCE_PYTHON ? [] : ["run", "python"];
  const lua = process.env.VIVID_CONFORMANCE_LUA ?? "luajit";
  const luaEnv = { LUA_CPATH: process.env.VIVID_CONFORMANCE_LUA_CPATH ??
    `lua/?.${process.platform === "win32" ? "dll" : "so"};;` };
  const bindings = [
    ["rust", binaries.conformance, [], ["--live"], {}],
    ["python", python, [...pythonArgs, "conformance/scenario.py"], [...pythonArgs, "conformance/live.py"], {}],
    ["typescript", process.execPath, ["conformance/scenario.mjs"], ["conformance/live.mjs"], {}],
    ["lua", lua, ["conformance/scenario.lua"], ["conformance/live.lua"], luaEnv],
  ];
  compareReports(bindings.map(([label, command, args, , env]) => report(label, host, [command, ...args], env)));
  console.log("ok    input reset, timed track recovery, presenter cleanup, pixels, constants and validation (four bindings)");
  const local = resolve(root, "../vivido/target/debug/vivido");
  const vivido = process.env.VIVID_CONFORMANCE_VIVIDO ?? (existsSync(local) ? local : null);
  if (vivido) {
    compareReports(bindings.map(([label, command, , args, env]) => report(label, python,
      [...pythonArgs, "conformance/host.py", resolve(vivido), command, ...args], env)), validateLiveReport);
    console.log("ok    activation, resume, retirement and partial transfer cancellation (four Vivido panes)");
  } else {
    console.log("skip  product workflows: set VIVID_CONFORMANCE_VIVIDO to a headless Vivido executable");
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) main();
