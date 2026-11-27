// Print this SDK's canonical conformance report.
//
// Runs the same scenarios every binding runs and prints the same report, so the comparison is
// between languages rather than between expectations.

const sdk = await import(process.env.VIVID_CONFORMANCE_JS_ENTRY ?? "../dist/index.js");
const { PaneSession, connect, constantTable, presenter } = sdk;

const PIXELS = Buffer.from([255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255]);
const PANE = 1;

function constants() {
  const values = {};
  for (const entry of constantTable()) {
    values[entry.name] = sdk[entry.name];
  }
  return values;
}

async function raster() {
  const running = await presenter.Presenter.start({ endpoint: "tcp:127.0.0.1:0" });
  try {
    const capability = running.issuePaneCapability(PANE);
    running.updateMetrics(PANE, 80, 24, 8, 16);
    const pane = await PaneSession.connect({
      endpointControl: running.endpoint(),
      rootSecret: capability,
      targetProfile: "terminal-surface-v1",
    });
    let result;
    try {
      await pane.showRgba(2, 2, PIXELS);
      const retained = await running.waitForMedia(PANE, 5000);
      const capture = await running.capturePane(PANE, 0);
      const layer = capture.layers[0];
      result = {
        retained,
        layers: capture.layers.length,
        skipped: capture.skipped.length,
        contentKind: layer?.contentKind ?? "none",
        pixels: layer?.pixels ? [...layer.pixels] : [],
      };
    } finally {
      await pane.close();
    }
    const deadline = performance.now() + 3000;
    let afterClose;
    do {
      afterClose = (await running.capturePane(PANE, 0)).layers.length;
      if (afterClose === 0) break;
      await new Promise(resolve => setTimeout(resolve, 10));
    } while (performance.now() < deadline);
    return { ...result, afterClose };
  } finally {
    await running.close();
  }
}

async function validation() {
  const session = await connect({ offline: true });
  try {
    const surface = await session.createSurface({ logicalWidth: 2, logicalHeight: 2 });
    const result = {};
    for (const [name, width] of [["zeroRasterWidth", 0], ["oversizedRasterWidth", 8193]]) {
      try {
        await session.createTrack(surface, { kind: "raster", width, height: 2 });
        result[name] = false;
      } catch (error) {
        if (!(error instanceof sdk.VividError)) throw error;
        result[name] = true;
      }
    }
    return result;
  } finally { await session.close(); }
}
async function input() {
  const session = await connect({ desktop: true, endpointControl: process.env.VIVID_CONFORMANCE_INPUT_ENDPOINT,
    rootSecret: process.env.VIVID_CONFORMANCE_INPUT_SECRET });
  try {
    const lane = await sdk.input.openLane(session);
    try {
      const enabled = await lane.setBinding({ producerEpoch: 1, contextId: 1, surfaceId: 1,
        surfaceGeneration: 1, requestedClasses: sdk.INPUT_CLASS_KEYBOARD, reason: 0, requestedWatchdogUs: 2000000 });
      const reset = await lane.waitEvent(2000);
      if (reset?.kind !== "reset") throw new Error("expected input reset");
      const disabled = await lane.setBinding({ producerEpoch: 2, contextId: 0, surfaceId: 0,
        surfaceGeneration: 0, requestedClasses: 0, reason: 1, requestedWatchdogUs: 0 });
      await lane.setBinding({producerEpoch:3,contextId:1,surfaceId:1,surfaceGeneration:1,
        requestedClasses:sdk.INPUT_CLASS_KEYBOARD,reason:0,requestedWatchdogUs:2000000});
      const start = performance.now();
      const parked = lane.waitEvent(4500);
      await new Promise(resolve => setTimeout(resolve, 50));
      await lane.close();
      const closed = await parked;
      if (performance.now()-start > 2500 || closed?.kind !== "lane_closed") throw new Error("closing a held input grant did not wake its reader");
      return { enabled: enabled.state, classes: enabled.effectiveClasses,
        reset: [reset.producerEpoch, reset.grantGeneration, reset.contextId, reset.surfaceId, reset.surfaceGeneration, reset.reason],
        disabled: disabled.state, disabledClasses: disabled.effectiveClasses };
    } finally { if (!lane.closed) await lane.close(); }
  } finally { await session.close(); }
}

async function playback() {
  const session = await connect({ offline: true });
  try {
    const surface = await session.createSurface({ logicalWidth: 2, logicalHeight: 2 });
    const track = await session.createTrack(surface, { kind: "audio", sampleRate: 48000, channels: 1,
      mode: sdk.TRACK_MODE_TIMED, extradata: Buffer.from("4f707573486561640101000080bb0000000000", "hex") });
    const channel = await session.openTrackChannel(track);
    await channel.sendAudio(Buffer.alloc(2), { packetId: (1n << 53n) + 1n, ptsUs: -20000, durationUs: 20000 });
    const before = await session.queryTrack(track);
    await session.play(track, { minimumBufferUs: 20000, maximumLatencyUs: 100000 });
    await session.pause(track);
    await session.flush(track, 1);
    let staleEpochRejected = false;
    try { await session.flush(track, 1); } catch (error) {
      if (!(error instanceof sdk.VividError)) throw error;
      staleEpochRejected = true;
    }
    await session.recoverChannel(track, Buffer.alloc(2));
    const after = await session.queryTrack(track);
    return { mode: before.mode, firstId: before.lastMediaId.toString(),
      firstGeneration: Number(before.channelGeneration), staleEpochRejected,
      epoch: after.mediaEpoch, recoveredGeneration: Number(after.channelGeneration), recoveredId: after.lastMediaId.toString() };
  } finally { await session.close(); }
}

const report = { constants: constants(), raster: await raster(), validation: await validation(), input: await input(), playback: await playback() };
// Plain stringify: a key allowlist here would apply at every nesting level and serialize the
// constant table as `{}`, which compares equal to anything.
process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
