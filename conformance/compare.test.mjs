import { test } from "node:test";
import { strict as assert } from "node:assert";
import { compareReports, validateLiveReport } from "./compare.mjs";

function valid() {
  return {
    constants: { ...Object.fromEntries(Array.from({ length: 100 }, (_, i) => [`C${i}`, i])), MIC_PACKET_US: 20000, MIC_PACKET_BYTES: 1920 },
    input: { enabled:1, classes:1, reset:[1,1,1,1,1,1], disabled:0, disabledClasses:0 },
    playback: { mode:2, firstId:"9007199254740993", firstGeneration:1, staleEpochRejected:true,
      epoch:1, recoveredGeneration:2, recoveredId:"9007199254740994" },
    raster: { afterClose:0, retained: true, layers: 1, skipped: 0, contentKind: "raster", pixels: [255, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 255, 255] },
    validation: { zeroRasterWidth: true, oversizedRasterWidth: true },
  };
}
const reports = (a, b) => [{ label: "rust", parsed: a }, { label: "binding", parsed: b }];
test("comparison accepts reordered keys but preserves nested values", () => {
  const reordered = valid();
  reordered.constants = Object.fromEntries(Object.entries(reordered.constants).reverse());
  compareReports(reports(valid(), reordered));
  compareReports(reports(valid(), valid()));
  const changed = valid(); changed.constants.C1 = 99;
  assert.throws(() => compareReports(reports(valid(), changed)), /differs/);
});
test("empty reports and a shared wrong microphone constant fail", () => {
  assert.throws(() => compareReports(reports({}, {})));
  const wrong = valid(); wrong.constants.MIC_PACKET_BYTES = 960;
  assert.throws(() => compareReports(reports(wrong, wrong)));
});
test("missing keys, additional keys, wrong pixels, and missing validation fail", () => {
  for (const change of [x => { delete x.constants.C1; }, x => { x.extra = true; }, x => { x.raster.pixels[0] = 0; }, x => { delete x.validation; }]) {
    const wrong = valid(); change(wrong);
    assert.throws(() => compareReports(reports(valid(), wrong)));
  }
});

test("common wrong reset, stale epoch, recovery ID and retained surface fail", () => {
  for (const change of [x => x.input.reset.splice(3, 1), x => { x.playback.staleEpochRejected = false; },
    x => { x.playback.firstId = Number(x.playback.firstId); }, x => { x.playback.recoveredGeneration = 1; },
    x => { x.raster.afterClose = 1; }]) {
    const wrong = valid(); change(wrong);
    assert.throws(() => compareReports(reports(wrong, wrong)));
  }
});

test("common wrong lease generation, cancellation, credit and stream offset fail", () => {
  const live = {lease:{id:"9007199254740993",sameSession:true,generations:[0,1],staleRejected:true},
    fileDrop:{afterWithdraw:2,binding:1,transfer:17,offset:0,received:4080,state:5,committedOffset:0}};
  compareReports(reports(live, live), validateLiveReport);
  for (const change of [x => { x.lease.generations[1] = 0; }, x => { x.lease.staleRejected = false; },
    x => { x.fileDrop.afterWithdraw = 5; }, x => { x.fileDrop.state = 4; }, x => { x.fileDrop.received = 8192; }, x => { x.fileDrop.committedOffset = 4080; }]) {
    const wrong = structuredClone(live); change(wrong);
    assert.throws(() => compareReports(reports(wrong, wrong), validateLiveReport));
  }
});
