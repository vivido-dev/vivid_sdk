const sdk = await import(process.env.VIVID_CONFORMANCE_JS_ENTRY ?? "../dist/index.js");
import { writeFileSync } from "node:fs";
import { setTimeout as delay } from "node:timers/promises";

const profiles = [sdk.PROFILE_CORE, sdk.PROFILE_LIVE_MEDIA, sdk.PROFILE_TERMINAL_SURFACE].sort();
const root = await sdk.connect({ optionalProfiles: [], requiredProfiles: [...profiles, sdk.PROFILE_FILE_DROP, sdk.PROFILE_FILE_DROP_WITHDRAW].sort() });
const contextId = Number(root.info().rootContextId);
const grant = await sdk.lease.createSessionLease(root, { contextId, leaseId: (1n << 53n) + 1n,
  permittedProfiles: profiles, cleanupPolicy: sdk.CLEANUP_SUSPEND_ON_UNCLEAN_LOSS, disconnectGraceUs: 12000000n });
const options = { requiredProfiles: profiles, optionalProfiles: [] };
await grant.activation.prepare(options);
const original = await grant.activation.connect();
const surface = await original.createSurface({ logicalWidth: 2, logicalHeight: 2 });
const track = await original.createTrack(surface, { kind: "raster", width: 2, height: 2 });
const before = original.info();
const ticket = await sdk.lease.prepareResume(original);
const retired = await sdk.lease.prepareResume(original);
await ticket.prepare(options);
await retired.prepare(options);
original.disconnect();
const deadline = performance.now() + 3000;
let resumed;
while (!resumed) {
  try { resumed = await ticket.connect(); } catch (error) {
    if (!(error instanceof sdk.VividError) || performance.now() >= deadline) throw error;
    await delay(20);
  }
}
await resumed.adoptSurface(surface);
await resumed.adoptTrack(track);
const after = resumed.info();
resumed.disconnect();
let staleRejected = false;
try { await retired.connect(); } catch (error) {
  if (!(error instanceof sdk.VividError)) throw error;
  staleRejected = true;
}
await sdk.lease.revokeSessionLease(root, contextId, grant.leaseId);
const binding = await sdk.fileDrop.setBinding(root, { producerEpoch: 1, contextId, surfaceId: 0, surfaceGeneration: 0,
  destination: sdk.fileDrop.DESTINATION_SHELL_CWD, maximumFileBytes: 65536, maximumRecordBody: 4096 });
writeFileSync(process.env.VIVID_CONFORMANCE_READY, "");
const offerDeadline = performance.now() + 8000;
let offer;
while (offer?.kind !== "fileDropOffered" && performance.now() < offerDeadline) offer = await root.waitEvent(500);
if (offer?.kind !== "fileDropOffered") throw new Error("file offer timed out");
const drop = { producerEpoch: binding.producerEpoch, grantGeneration: binding.grantGeneration, contextId,
  surfaceId: 0, surfaceGeneration: 0, dropId: offer.objectId };
const accepted = await sdk.fileDrop.accept(root, { drop, transferId: 17, transferGeneration: 1,
  maximumRecordBody: 4096, initialMaximumBodyBytes: 4096, initialMaximumRecords: 1 });
await sdk.fileDrop.withdrawBinding(root, {producerEpoch: 2n, contextId, surfaceId: 0, surfaceGeneration: 0});
const afterWithdraw = (await sdk.fileDrop.query(root, drop.dropId)).state;
const transfer = await sdk.fileDrop.openTransfer(root, { ...drop, transferId: 17, transferGeneration: 1,
  declaredLength: Number(offer.declaredLength), maximumRecordBody: 4096, maximumBodyBytes: 4096, maximumRecords: 1 });
transfer.setReadDeadline(4000000);
const first = await transfer.readEvent();
if (first.kind !== "data" || !first.bytes.every(byte => byte === 120)) throw new Error("wrong first data record");
let settled = false;
const pending = transfer.readEvent().then(() => true, error => {
  if (!(error instanceof sdk.VividError)) throw error;
  return false;
}).finally(() => { settled = true; });
for (let i=0; i<5; i++) {
  await delay(10);
  if (settled) throw new Error("transfer read completed beyond granted credit");
}
if (transfer.closed) throw new Error("pending transfer prematurely closed");
try { await transfer.readEvent(); throw new Error("concurrent transfer read accepted"); }
catch (error) { if (!(error instanceof sdk.VividError) || !error.message.includes("pending operation")) throw error; }
await transfer.close();
if (await pending) throw new Error("unexpected data after local shutdown");
await sdk.fileDrop.cancel(root, drop, 1);
const status = await sdk.fileDrop.query(root, drop.dropId);
await root.close();
console.log(JSON.stringify({
  lease: { id: grant.leaseId.toString(), sameSession: before.sessionId === after.sessionId,
    generations: [Number(before.resumeGeneration), Number(after.resumeGeneration)], staleRejected },
  fileDrop: { afterWithdraw, received: first.bytes.length, offset: first.offset, binding: binding.state, transfer: accepted.transferId, state: status.state, committedOffset: status.committedOffset }
}));
