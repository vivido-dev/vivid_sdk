import assert from "node:assert/strict";
import { execFile, execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { once } from "node:events";
import { copyFileSync, createReadStream, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createServer } from "node:http";
import { join } from "node:path";
import { promisify } from "node:util";

// A consumer normally requests just the wrapper. Let npm discover the native
// dependency using the manifests from the two packages actually installed.
export async function checkRegistryInstall(dir, installed, wrapper, addon, npmCli) {
  const consumer = join(dir, "by-name");
  mkdirSync(consumer);
  writeFileSync(join(consumer, "package.json"), '{"private":true}');
  copyFileSync(join(installed, "smoke.mjs"), join(consumer, "smoke.mjs"));
  const packages = new Map();
  const files = new Map();
  for (const [name, filename] of [[wrapper.name, wrapper.filename], [addon.name, addon.filename]]) {
    const manifest = JSON.parse(readFileSync(join(installed, "node_modules", name, "package.json")));
    const path = join(dir, filename);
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
    const args = [
      npmCli, "install", `${wrapper.name}@${wrapper.version}`,
      "--include=optional", "--ignore-scripts", "--no-audit", "--no-fund", "--fetch-retries=0", "--package-lock",
      "--registry", registry, `--@vivido:registry=${registry}`, "--cache", join(dir, "by-name-cache"),
    ];
    await promisify(execFile)(process.execPath, args, { cwd: consumer });
    const lock = JSON.parse(readFileSync(join(consumer, "package-lock.json")));
    assert.deepEqual(Object.keys(lock.packages[""].dependencies), [wrapper.name]);
    const native = lock.packages[`node_modules/${addon.name}`];
    assert.equal(native.optional, true);
    assert.equal(native.resolved, registry + addon.filename);
    execFileSync(process.execPath, ["smoke.mjs"], { cwd: consumer, stdio: "inherit" });
  } finally {
    await new Promise((resolve) => server.close(resolve));
  }
}
