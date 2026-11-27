import { strict as assert } from "node:assert";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { inspect } from "node:util";

import { PaneSession, connect, lease, presenter } from "../../dist/index.js";

const SOURCE = fileURLToPath(new URL("../../ts/src/", import.meta.url));

test("no source file carries capability material into a log or a URL", () => {
  // The rule the repository states for every product: capability material stays out of logs,
  // command arguments, URLs, and diagnostics.
  const forbidden = [
    /console\.log\([^)]*secret/i,
    /console\.log\([^)]*token/i,
    /URLSearchParams/,
    /document\.cookie/,
    /localStorage/,
  ];
  for (const name of readdirSync(SOURCE)) {
    if (!name.endsWith(".ts")) continue;
    const text = readFileSync(join(SOURCE, name), "utf8");
    for (const pattern of forbidden) {
      assert.ok(!pattern.test(text), `${name} matches ${pattern}`);
    }
  }
});

test("lease identities retain the complete wire width and credentials remain opaque", async () => {
  const session = await connect({ offline: true });
  try {
    for (const leaseId of [2n ** 32n, 2n ** 53n, 2n ** 53n + 1n, 2n ** 64n - 1n]) {
      const ready = await lease.createSessionLease(session, {
        contextId: 1n, leaseId,
        permittedProfiles: ["vivid-core-control-v1", "terminal-surface-v1"],
      });
      assert.equal(ready.leaseId, leaseId);
      assert.equal(ready.activation.leaseId, leaseId);
      assert.equal(ready.activation.contextId, 1n);
      assert.equal(ready.activation.sessionId, undefined);
      assert.equal(ready.activation.resumeGeneration, undefined);
      assert.ok(!("activationSecretHex" in ready));
      assert.deepEqual(Reflect.ownKeys(ready.activation), []);
      assert.doesNotMatch(inspect(ready, {showHidden:true}), /[0-9a-f]{64}/);
      await assert.rejects(ready.activation.connect(), /prepare/);
    }
    const options = {contextId: 1, permittedProfiles: ["vivid-core-control-v1", "terminal-surface-v1"]};
    for (const leaseId of [-1n, 1n << 64n, Number.MAX_SAFE_INTEGER + 1, "2", true]) {
      await assert.rejects(lease.createSessionLease(session, {...options, leaseId}));
    }
    await assert.rejects(lease.prepareResume(session), /non-resumable/);
  } finally {
    await session.close();
  }
});

test("a pane capability is not retained on the presenter handle", async () => {
  const running = await presenter.Presenter.start({ endpoint: "tcp:127.0.0.1:0" });
  try {
    const capability = running.issuePaneCapability(1);
    assert.equal(capability.length, 64);
    assert.ok(!inspect(running).includes(capability), "util.inspect");
    assert.ok(!JSON.stringify(running).includes(capability), "JSON.stringify");
    assert.ok(!running.endpoint().includes(capability), "endpoint");
  } finally {
    await running.close();
  }
});

test("pane sessions do not retain the endpoint or the secret", async () => {
  const pane = await PaneSession.connect({ offline: true });
  try {
    const debug = inspect(pane);
    assert.ok(!/secret/i.test(debug));
    assert.ok(!/endpoint/i.test(debug));
  } finally {
    await pane.close();
  }
});

test("number-typed native results reject inaccurate scalars and nested counters", async () => {
  const { call, callSync } = await import("../../dist/native.js");
  assert.throws(() => callSync(() => 2 ** 53), /safe number range/);
  await assert.rejects(call(Promise.resolve({ rows: [{ revision: 2 ** 53 }] })), /safe number range/);
  const payload = { records: Number.MAX_SAFE_INTEGER, revision: (1n << 64n) - 1n };
  assert.equal(await call(Promise.resolve(payload)), payload);
});
