// Copy into a fresh consumer directory before running, so resolution starts at the install.
import assert from "node:assert/strict";
import { Buffer } from "node:buffer";
import process from "node:process";
import { PaneSession, presenter } from "@vivido/vivid-sdk";
const host = await presenter.Presenter.start({ endpoint: "tcp:127.0.0.1:0" });
try {
  const endpoint = host.endpoint();
  const secret = host.issuePaneCapability(1);
  host.updateMetrics(1, 80, 24, 8, 16);
  const session = await PaneSession.connect({ endpointControl: endpoint, rootSecret: secret, targetProfile: "terminal-surface-v1" });
  try {
    const pixels = Buffer.from([23, 45, 67, 255]);
    await session.showRgba(1, 1, pixels);
    assert.equal(await host.waitForMedia(1, 5000), true);
    const capture = await host.capturePane(1, 0);
    assert.deepEqual(Buffer.from(capture.layers[0].pixels), pixels);
  } finally {
    await session.close();
  }
} finally {
  await host.close();
}

const runtime = process.versions.bun ? `Bun ${process.versions.bun}`
  : globalThis.Deno ? `Deno ${Deno.version.deno}` : `Node ${process.versions.node}`;
console.log(`${runtime} (${process.platform}-${process.arch}) captured RGBA 23,45,67,255`);
