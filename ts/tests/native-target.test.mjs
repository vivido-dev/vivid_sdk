import assert from "node:assert/strict";
import test from "node:test";
import { nativeTarget } from "../../dist/native-target.js";

test("Linux addon selection respects the runtime architecture and libc", () => {
  assert.deepEqual(nativeTarget("linux", "x64", () => ({ header: { glibcVersionRuntime: "2.39" } })),
    { suffix: "linux-x64-gnu", libc: "glibc" });
  assert.deepEqual(nativeTarget("linux", "arm64", () => ({ sharedObjects: ["/lib/ld-musl-aarch64.so.1"] })),
    { suffix: "linux-arm64-musl", libc: "musl" });
  assert.throws(() => nativeTarget("linux", "arm64", () => ({})), /cannot determine Linux libc/);
  const noReport = () => { throw new Error("system report requested"); };
  assert.deepEqual(nativeTarget("linux", "arm64", noReport, "aarch64-unknown-linux-gnu"),
    { suffix: "linux-arm64-gnu", libc: "glibc" });
  assert.deepEqual(nativeTarget("linux", "x64", noReport, "x86_64-unknown-linux-musl"),
    { suffix: "linux-x64-musl", libc: "musl" });
  assert.deepEqual(nativeTarget("linux", "arm64", noReport, "aarch64-alpine-linux-musl"),
    { suffix: "linux-arm64-musl", libc: "musl" });
  assert.throws(() => nativeTarget("linux", "arm64", () => ({}), "x86_64-unknown-linux-gnu"),
    /cannot determine Linux libc/);
});
