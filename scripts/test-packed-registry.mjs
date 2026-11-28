import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { copyFileSync, createReadStream, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { promisify } from "node:util";

// The release contract is independent of the dependencies declared by the archive under test.
const releaseTargets = [
  "darwin-arm64", "darwin-x64", "linux-arm64-gnu", "linux-arm64-musl",
  "linux-x64-gnu", "linux-x64-musl", "win32-arm64", "win32-x64",
];

// A consumer normally requests just the wrapper. Let npm discover the native
// dependency using the metadata and bytes from the available release archives.
export async function checkRegistryInstall(dir, archives, installed, wrapper, addon, npmCli, options = {}) {
  const consumer = join(dir, "by-name");
  mkdirSync(consumer);
  writeFileSync(join(consumer, "package.json"), '{"private":true}');
  copyFileSync(join(installed, "smoke.mjs"), join(consumer, "smoke.mjs"));
  const packages = new Map();
  const files = new Map();
  const wrapperManifest = JSON.parse(readFileSync(join(installed, "node_modules", wrapper.name, "package.json")));
  if (options.allTargets) {
    assert.deepEqual(Object.keys(wrapperManifest.optionalDependencies).sort(),
      releaseTargets.map(target => `${wrapper.name}-${target}`),
      "the release wrapper must declare every supported native package");
  }
  const candidates = [wrapper, addon];
  for (const [name, version] of Object.entries(wrapperManifest.optionalDependencies)) {
    const filename = `${name.slice(1).replace("/", "-")}-${version}.tgz`;
    if (name !== addon.name && existsSync(join(archives, filename))) candidates.push({ name, filename });
  }
  if (options.allTargets) {
    const available = new Set(candidates.map(({ name }) => name));
    const missing = Object.keys(wrapperManifest.optionalDependencies).filter((name) => !available.has(name));
    assert.deepEqual(missing, [], "the release catalog is missing native archives: " + missing.join(", "));
  }
  for (const { name, filename } of candidates) {
    // Read foreign manifests without installing or loading the native module.
    const manifest = name === wrapper.name || name === addon.name
      ? JSON.parse(readFileSync(join(installed, "node_modules", name, "package.json")))
      : JSON.parse(execFileSync("tar", ["-xzOf", join(archives, filename), "package/package.json"], { encoding: "utf8" }));
    assert.equal(manifest.name, name);
    assert.equal(manifest.version, wrapper.version);
    if (name !== wrapper.name) {
      const target = name.slice(wrapper.name.length + 1);
      assert.ok(name.startsWith(wrapper.name + "-") && releaseTargets.includes(target),
        `unknown native release package ${name}`);
      const [os, cpu, abi] = target.split("-");
      assert.deepEqual(manifest.os, [os], `incorrect OS constraint for ${name}`);
      assert.deepEqual(manifest.cpu, [cpu], `incorrect CPU constraint for ${name}`);
      const libc = abi === "gnu" ? "glibc" : abi;
      assert.deepEqual(manifest.libc, libc ? [libc] : undefined, `incorrect libc constraint for ${name}`);
    }
    const path = join(archives, filename);
    files.set("/" + filename, path);
    packages.set("/" + name, {
      manifest,
      filename,
      integrity: "sha512-" + createHash("sha512").update(readFileSync(path)).digest("base64"),
    });
  }
  const server = createServer((request, response) => {
    const path = request.url.replace(/%2f/gi, "/");
    if (files.has(path)) {
      createReadStream(files.get(path)).pipe(response);
      return;
    }
    const entry = packages.get(path);
    if (!entry) {
      response.writeHead(404).end();
      return;
    }
    const { manifest, filename, integrity } = entry;
    const version = manifest.version;
    const dist = { tarball: registry + filename, integrity };
    response.setHeader("content-type", "application/json");
    response.end(JSON.stringify({
      name: manifest.name,
      "dist-tags": { latest: version },
      versions: { [version]: { ...manifest, dist } },
    }));
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const registry = `http://127.0.0.1:${server.address().port}/`;
  try {
    const portable = Boolean(options.writeLock || options.verifyLock);
    const common = ["--include=optional", "--ignore-scripts", "--no-audit", "--no-fund", "--fetch-retries=0",
      "--registry", registry, `--@vivido:registry=${registry}`, "--cache", join(dir, "by-name-cache")];
    const lockPath = join(consumer, "package-lock.json");
    if (options.verifyLock) {
      copyFileSync(options.verifyLock, lockPath);
      writeFileSync(join(consumer, "package.json"), JSON.stringify({
        private: true, dependencies: { [wrapper.name]: wrapper.version },
      }));
    }
    const validateLock = () => {
      const lock = JSON.parse(readFileSync(lockPath));
      assert.deepEqual(Object.keys(lock.packages[""].dependencies), [wrapper.name]);
      assert.deepEqual(Object.keys(lock.packages).sort(),
        ["", ...candidates.map(({ name }) => `node_modules/${name}`)].sort());
      for (const { name, filename } of candidates) {
        const entry = lock.packages[`node_modules/${name}`];
        assert.equal(entry.version, wrapper.version);
        const artifact = packages.get("/" + name);
        assert.equal(entry.integrity, artifact.integrity, `archive changed for ${name}`);
        if (portable) {
          for (const field of ["os", "cpu", "libc"]) {
            assert.deepEqual(entry[field], artifact.manifest[field],
              `lockfile must preserve ${name} package constraint ${field}`);
          }
        }
        if (name !== wrapper.name) assert.equal(entry.optional, true);
        assert.equal(entry.resolved, portable ? undefined : registry + filename);
      }
    };
    if (options.verifyLock) {
      validateLock();
      await promisify(execFile)(process.execPath, [npmCli, "ci", ...common], { cwd: consumer });
      assert.deepEqual(readFileSync(lockPath), readFileSync(options.verifyLock));
    } else {
      const args = ["install", `${wrapper.name}@${wrapper.version}`, "--save-exact", "--package-lock", ...common];
      if (portable) args.push("--omit-lockfile-registry-resolved");
      await promisify(execFile)(process.execPath, [npmCli, ...args], { cwd: consumer });
      validateLock();
    }
    for (const { name } of candidates) {
      assert.equal(existsSync(join(consumer, "node_modules", name)), name === wrapper.name || name === addon.name,
        `unexpected installed package selection for ${name}`);
    }
    execFileSync(process.execPath, ["smoke.mjs"], { cwd: consumer, stdio: "inherit" });
    if (options.writeLock) copyFileSync(lockPath, options.writeLock);
    return consumer;
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
}
