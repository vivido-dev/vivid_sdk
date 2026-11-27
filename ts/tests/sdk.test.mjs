import { strict as assert } from "node:assert";
import { test } from "node:test";

import {
  ClosedHandleError,
  FIT_CONTAIN,
  MILESTONE_OUTPUT_READY,
  PROFILE_CORE,
  ROLE_FIGURE,
  SLOT_RASTER,
  VividError,
  connect,
  constantNames,
  constantTable,
  probeEncodedImage,
} from "../../dist/index.js";

const PNG = Buffer.from(
  "89504e470d0a1a0a0000000d4948445200000080000000400806000000",
  "hex",
);

test("constants come from the SDK table", () => {
  // A value here and in Rust is one value; a copy here and in Rust is two.
  assert.equal(PROFILE_CORE, "vivid-core-control-v1");
  assert.equal(MILESTONE_OUTPUT_READY, 16);
  assert.equal(FIT_CONTAIN, 2);
  assert.equal(SLOT_RASTER, 3);
  assert.ok(constantTable().length > 90);
});

test("file-drop withdrawal validates its profile and exact owner identity", async () => {
  const { fileDrop, PROFILE_FILE_DROP, PROFILE_FILE_DROP_WITHDRAW } = await import("../../dist/index.js");
  const scope = { producerEpoch: 9007199254740993n, contextId: 1n, surfaceId: 0n, surfaceGeneration: 0n };
  const legacy = await connect({ dryRun: true, optionalProfiles: [PROFILE_FILE_DROP] });
  const session = await connect({ dryRun: true, optionalProfiles: [PROFILE_FILE_DROP, PROFILE_FILE_DROP_WITHDRAW] });
  try {
    await assert.rejects(fileDrop.withdrawBinding(legacy, scope), /was not negotiated/);
    await fileDrop.withdrawBinding(session, scope);
    await assert.rejects(fileDrop.withdrawBinding(session, { ...scope, contextId: 0n }));
  } finally {
    await session.close();
    await legacy.close();
  }
});

test("every table name is reachable from the package", async () => {
  const published = await import("../../dist/index.js");
  // The table is the SDK's; a name it carries that this package does not re-export is a
  // constant TypeScript callers cannot use, which is the drift this guards against.
  const missing = constantNames().filter(
    (name) => !(name in published) && name !== "MAX_TRACK_WAIT_TIMEOUT_US",
  );
  assert.deepEqual(missing, []);
});

test("image probing reads header metadata and rejects missing headers", () => {
  const info = probeEncodedImage(PNG);
  assert.equal(info.encoding, 1);
  assert.equal(info.width, 128);
  assert.equal(info.height, 64);
  assert.equal(info.encodedLength, PNG.length);
  assert.throws(() => probeEncodedImage(PNG.subarray(0, 12)), VividError);
  assert.throws(() => probeEncodedImage(Buffer.from("GIF89a")), VividError);
});

test("an offline session drives surfaces, tracks, and channels", async () => {
  const session = await connect({ offline: true });
  try {
    assert.equal(session.closed, false);
    const surface = await session.createSurface({
      logicalWidth: 2,
      logicalHeight: 2,
      role: ROLE_FIGURE,
    });
    const track = await session.createTrack(surface, {
      kind: "raster",
      width: 2,
      height: 2,
    });
    assert.equal(track.kind, "raster");
    const channel = await session.openTrackChannel(track);
    const sequence = await channel.sendRaster(Buffer.alloc(2 * 2 * 4), {
      epoch: 0,
      frameId: 1,
    });
    assert.ok(sequence > 0);
    assert.equal(channel.mediaCreditAvailable(16), true);
    const pressure = channel.takeSendPressure();
    assert.equal(pressure.records, 1);
    assert.ok(await channel.eos());
    await channel.close();
    assert.equal(channel.closed, true);
    await assert.rejects(channel.grantAudioInput(), ClosedHandleError);
    await assert.rejects(channel.takeAudioInput(), ClosedHandleError);
  } finally {
    await session.close();
  }
});

test("a closed handle is a distinct error class", async () => {
  const session = await connect({ offline: true });
  await session.close();
  let failure;
  try {
    session.info();
    assert.fail("a closed session must refuse a handle read");
  } catch (error) {
    failure = error;
  }
  assert.ok(failure instanceof ClosedHandleError);
  assert.ok(failure instanceof VividError);
  assert.equal(failure.closed, true);
  assert.equal(failure.message, "session is closed");
});

test("waitTrack reports a satisfied condition", async () => {
  const session = await connect({ offline: true });
  try {
    const surface = await session.createSurface({ logicalWidth: 2, logicalHeight: 2 });
    const track = await session.createTrack(surface, {
      kind: "raster",
      width: 2,
      height: 2,
    });
    const waited = await session.waitTrack(track, 7, undefined, 1000); // ChannelAccepted
    assert.equal(waited.trackId, BigInt(track.id));
    assert.equal(waited.condition, 7);
  } finally {
    await session.close();
  }
});

test("events iterate and end when the session closes", async () => {
  const session = await connect({ offline: true });
  const seen = [];
  const pump = (async () => {
    for await (const event of session.events({ timeoutMs: 50 })) {
      seen.push(event.kind);
    }
  })();
  await session.close();
  await pump;
  assert.ok(Array.isArray(seen));
});

test("a channel stamps its own frame ids", async () => {
  // The SDK requires media IDs to be nonzero and strictly increasing, so a wrapper that made
  // every call without an explicit id send frame 1 would work once and then fail confusingly.
  const session = await connect({ offline: true });
  try {
    const surface = await session.createSurface({ logicalWidth: 2, logicalHeight: 2 });
    const track = await session.createTrack(surface, { kind: "raster", width: 2, height: 2 });
    const channel = await session.openTrackChannel(track);
    const frame = Buffer.alloc(2 * 2 * 4);
    const first = await channel.sendRaster(frame);
    const second = await channel.sendRaster(frame);
    const third = await channel.sendRasterAdaptive(frame);
    assert.ok(second > first, `${second} must follow ${first}`);
    assert.ok(third > second, `${third} must follow ${second}`);
    // An explicit id still wins, and the sequence continues past it.
    const explicit = await channel.sendRaster(frame, { frameId: 100 });
    assert.ok(explicit > third);
  } finally {
    await session.close();
  }
});

test("invalid numbers are rejected before IDs or geometry can be changed", async () => {
  const session = await connect({ offline: true });
  try {
    for (const contextId of [-1, -0.5, NaN, Infinity, 2 ** 53]) {
      await assert.rejects(session.createSurface({ logicalWidth: 2, logicalHeight: 2, contextId }), VividError);
    }
    await assert.rejects(session.createSurface({ logicalWidth: 2, logicalHeight: 2, scaleDenominator: 0 }), VividError);
    const surface = await session.createSurface({ logicalWidth: 2, logicalHeight: 2 });
    for (const config of [
      { width: 2 ** 32 + 2 },
      { maximumDeltaOperations: 257 },
      { maximumRateMillihertz: NaN },
      { maximumEncodedBitsPerSecond: -1 },
    ]) {
      await assert.rejects(session.createTrack(surface, { kind: "raster", width: 2, height: 2, ...config }), VividError);
    }
    await assert.rejects(session.createTrack(surface, { kind: "audio", sampleRate: 48000, channels: 257 }), VividError);
    await assert.rejects(session.waitEvent(Number.MAX_VALUE), VividError);
    const track = await session.createTrack(surface, { kind: "raster", width: 2, height: 2 });
    const channel = await session.openTrackChannel(track);
    try {
      await assert.rejects(channel.sendRaster(Buffer.alloc(16), { epoch: 2 ** 32 }), VividError);
      await channel.sendRaster(Buffer.alloc(16), { frameId: 1 });
    } finally { await channel.close(); }
  } finally { await session.close(); }
});

test("submodule constants agree with the root and the microphone wire shape", async () => {
  const sdk = await import("../../dist/index.js");
  assert.equal(sdk.pipeline.MIC_PACKET_BYTES, 1920);
  for (const module of [sdk.pipeline, sdk.lease, sdk.fileDrop]) {
    for (const [name, value] of Object.entries(module)) {
      if (/^[A-Z_]+$/.test(name) && name in sdk) assert.equal(value, sdk[name], name);
    }
  }
});

test("audio packets preserve wide IDs and signed timestamps", async () => {
  const session = await connect({ offline: true });
  try {
    const surface = await session.createSurface({ logicalWidth: 2, logicalHeight: 2 });
    const track = await session.createTrack(surface, {
      kind: "audio", sampleRate: 48000, channels: 1,
      extradata: Buffer.from("4f707573486561640101000080bb0000000000", "hex"),
    });
    const channel = await session.openTrackChannel(track);
    const send = (packetId, ptsUs) => channel.sendAudio(Buffer.alloc(2), { packetId, ptsUs, durationUs: 20_000 });
    const signedLimit = 1n << 63n;
    const first = 1n << 53n;
    const maximum = (1n << 64n) - 1n;
    assert.equal(typeof await send(first, -signedLimit), "bigint");
    assert.equal((await session.queryTrack(track)).lastMediaId, first);
    await send(undefined, signedLimit - 1n);
    assert.equal((await session.queryTrack(track)).lastMediaId, first + 1n);
    for (const invalid of [signedLimit, -signedLimit - 1n, 2 ** 53]) {
      await assert.rejects(send(maximum, invalid), VividError);
    }
    await assert.rejects(send(maximum + 1n, 0), VividError);
    const recovered = await session.recoverChannel(track, Buffer.alloc(2));
    assert.equal((await session.queryTrack(track)).lastMediaId, first + 2n);
    assert.equal(await recovered.nextPacketId(), first + 3n);
    await recovered.sendAudio(Buffer.alloc(2), { ptsUs: 0, durationUs: 20_000, packetId: maximum - 1n });
    await recovered.sendAudio(Buffer.alloc(2), { ptsUs: 0, durationUs: 20_000 });
    assert.equal((await session.queryTrack(track)).lastMediaId, maximum);
    await assert.rejects(recovered.nextPacketId(), VividError);
    await assert.rejects(session.recoverChannel(track, Buffer.alloc(2)), VividError);
  } finally {
    await session.close();
  }
});

test("closing parked session, channel and presenter waits leaves the event loop responsive", { timeout: 8000 }, async () => {
  const { presenter } = await import("../../dist/index.js");
  const session = await connect({ offline: true });
  const surface = await session.createSurface({logicalWidth:2, logicalHeight:2});
  const track = await session.createTrack(surface, {kind:"raster", width:2, height:2});
  const channel = await session.openTrackChannel(track);
  const host = await presenter.Presenter.start({endpoint:"tcp:127.0.0.1:0"});
  assert.equal(await session.waitEvent(5), null);
  assert.equal(await channel.waitEvent(5), null);
  for (const handle of [session,channel]) assert.equal((await handle.events({timeoutMs:5}).next()).done, true);
  const waits = [session.waitEvent(4500), channel.waitEvent(4500), host.waitForMedia(7,4500)];
  let beats = 0;
  const timer = setInterval(() => { beats++; }, 5);
  const start = performance.now();
  try {
    await new Promise(resolve => setTimeout(resolve, 80));
    await Promise.all([channel.close(),session.close(),host.close()]);
    assert.deepEqual(await Promise.all(waits), [null,null,false]);
    assert.ok(beats >= 3);
    assert.ok(performance.now() - start < 2500, "close must interrupt the original deadline");
    await assert.rejects(session.waitEvent(5), ClosedHandleError);
    await assert.rejects(channel.waitEvent(5), ClosedHandleError);
    for (const handle of [session,channel]) assert.equal((await handle.events({timeoutMs:5}).next()).done, true);
  } finally { clearInterval(timer); }
});

test("a quiet live session delivers a single terminal event on peer shutdown", {timeout:4000}, async () => {
  const { presenter } = await import("../../dist/index.js");
  const host = await presenter.Presenter.start({endpoint:"tcp:127.0.0.1:0"});
  const capability = host.issuePaneCapability(8);
  host.updateMetrics(8,80,24,8,16);
  const session = await connect({endpointControl:host.endpoint(),rootSecret:capability});
  assert.equal(await session.waitEvent(10),null);
  const event = session.waitEvent(2000);
  host.revokePane(8);
  assert.equal((await event)?.kind,"connectionClosed");
  assert.equal(await session.waitEvent(100),null);
  session.disconnect();
  await host.close();
});
