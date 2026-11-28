# vivid-sdk for TypeScript

See [pane overlays](docs/OVERLAYS.md) for interactive windows, submission receipts, and viewport events.

See the [progressive examples](examples/README.md) for six runnable tutorials in each language, from displaying an image to a producer/presenter round trip.

`@vivido/vivid-sdk` is the TypeScript SDK for Vivid Protocol 1.5, for both roles. The local 2.0.0 wrapper and matching addon tarballs passed a producer/presenter pixel round trip on macOS arm64 and Linux arm64 with glibc or musl. All three targets used clean installs under Node 20, 22 and 24 and Bun 1.3.14. Deno passed at 2.9.6 on macOS and Debian and at 2.3.1 on Alpine. Under QEMU, Linux x64 glibc and musl also passed clean installs with all three Node majors, Bun and Deno. The packed Windows ARM64 and x64 addons also passed under Wine with Windows Node 20, 22 and 24, Bun 1.3.14 and Deno 2.9.6. Physical x64 Linux, Intel macOS and native Windows installs remain open.

The package produces media. Its `presenter` export accepts it. One
artifact carries both, so a program can be either end of a session — or, as the tests do, both at
once.

It is a native addon over the Rust SDK rather than a reimplementation of it. Constants, resource
claims, and image container parsing all come from the SDK, so this package cannot disagree with the
Rust one about a wire value — and the [conformance check](conformance/README.md) proves the
agreement rather than assuming it.

```ts
import { ROLE_FIGURE, connect } from "@vivido/vivid-sdk";

const session = await connect();
const surface = await session.createSurface({
  logicalWidth: 2,
  logicalHeight: 2,
  role: ROLE_FIGURE,
  title: "pixel",
});
await session.placeTerminalSurface(surface, {
  nodeId: 1,
  width: 2,
  height: 1,
});
const track = await session.createTrack(surface, { kind: "raster", width: 2, height: 2 });
const channel = await session.openTrackChannel(track);
// One tightly packed sRGB RGBA8 frame: four red pixels.
await channel.sendRaster(Buffer.from([200, 0, 0, 255, 200, 0, 0, 255, 200, 0, 0, 255, 200, 0, 0, 255]));
```

The record-body, in-flight, and retained-pixel claims follow from the geometry and are computed
in Rust with checked arithmetic. The same is true of `maximumEncodedBitsPerSecond` and the per-kind rate defaults, so a
track configuration here is the intent rather than a transcription of the SDK's own numbers.

Everything blocking is asynchronous. Native calls run on the addon's worker pool, so a flow wait or
a control round trip never holds the event loop.

The channel blocks only its own sender when cumulative flow maxima are exhausted. Control,
unrelated tracks, and realtime audio remain independently serviced. `channel.eos()` writes EOS after
the last media record on that same connection.

Use `waitTrack()` with a bounded timeout before activation or when waiting for presentation,
playback, channel, or loss milestones.

## Events

Session and channel events are async iterators. Each step parks a worker on a bounded wait, so the
loop costs nothing while the session is quiet:

```ts
for await (const event of session.events()) {
  if (event.kind === "anchorReady") {
    // ...
  }
}
```

The iteration ends at `connectionClosed` — the last event a session produces — or when the session
is closed underneath it. Passing `{ signal }` stops it sooner.

```ts
const controller = new AbortController();
for await (const event of channel.events({ signal: controller.signal })) { /* ... */ }
```

## Errors

Every rejection is a class. `VividError` carries a `code`, and `ClosedHandleError` extends it for a
handle used after it was closed, so a caller can tell "this session is finished" from "this request
was refused" without matching on a message:

```ts
import { ClosedHandleError, VividError } from "@vivido/vivid-sdk";

try {
  await channel.sendRaster(frame);
} catch (error) {
  if (error instanceof ClosedHandleError) return;
  if (error instanceof VividError) console.error(error.code, error.message);
  throw error;
}
```

## Presenter

A presenter binds an endpoint, issues a capability per pane, and holds the retained scene a
producer sends. Reading a pane is pull-based: there are no callbacks and no queue to drain, so a
slow reader cannot stall the presenter, and `waitForMedia` is a bounded wait for something to read.

```ts
import { presenter } from "@vivido/vivid-sdk";

const running = await presenter.Presenter.start({ endpoint: "tcp:127.0.0.1:0" });
try {
  running.updateMetrics(1, 80, 24, 8, 16);
  const capability = running.issuePaneCapability(1); // hand to exactly one producer

  // ... a producer connects to running.endpoint() with that capability and sends a frame ...

  if (await running.waitForMedia(1, 5000)) {
    for (const layer of (await running.capturePane(1)).layers) {
      layer.contentKind; // "raster" | "encodedImage"
      layer.pixels;      // the decoded frame, for a raster layer
    }
  }
} finally {
  await running.close();
}
```

`tcp:` endpoints are restricted to loopback, and port 0 binds an ephemeral port that
`running.endpoint()` then reports. A Unix path is created owner-only and removed on close.

A pane capability is capability material: hand it to one producer over something that is not a
command line, and do not log it. It does not appear in `inspect`, `JSON.stringify`, or a spread.

`capturePane` composes the producer's own retained surfaces. It is not a screenshot — terminal text
belongs to a renderer, and this presenter has none. A capture that produced nothing says why in
`skipped`: `undecoded_video` will never produce pixels here, while `no_retained_pixels` is worth
retrying.

## Pane sessions

`PaneSession` is the one-image-per-pane convenience layer, and the shortest path from a frame to a
screen:

```ts
import { PaneSession } from "@vivido/vivid-sdk";

await using pane = await PaneSession.connect();
await pane.showEncodedImage(png, { title: "figure" });
await pane.showRgba(width, height, rgba);
await pane.clear();
```

`await using` closes the presentation and the session when the block exits. The node, surface, and
track lifecycle is the SDK's; this class adds discovery options and nothing else.

## Automation client

`automation` drives the terminal runtimes over their local automation endpoints — the same socket
the CLIs use, without spawning one: `vivido` (windows, keys, grid reads, waits), `vivida` (which
embeds vivido's host and adds workspace layout on the same endpoint), and `vvmux` (panes, tabs,
agents, over the VVMX framing).

```ts
import { automation } from "@vivido/vivid-sdk";

const v = await automation.vividoConnect({ target: "scratch" });
const before = (await v.request("inspect", { window_id: 1 })).window.sequences.screen;
await v.request("typing", { text: "npm test", window_id: 1 });
await v.request("wait_text", {
  text: "passing",
  regex: false,
  after_screen: before,
  common: { timeout: 30000, target: { window_id: 1 } },
});
v.close();

const m = await automation.vvmuxConnect("default");
const panes = await m.request({ method: "list_panes" });
m.close();
```

Params mirror the *serde* shape of each runtime's request struct, not its CLI flags: clap's
`flatten` and defaults do not apply to serde, so structs flattened on the command line arrive as
nested objects (`target`, `common`), and fields the CLI would default are still required on the
wire when the struct lacks `#[serde(default)]`. A `hello` handshake on connect answers with the
capability document naming what the instance claims.

Errors are typed: a failed reply throws `AutomationError` carrying the runtime's `code`, `message`,
and optional `data`. Discovery follows the CLI's own order, and a named target that has gone away is
an error, never a silent fall-through to another instance.

Automation connects on Linux and macOS under a single effective user ID. Discovery checks the
socket file owner and reads named registries from an owner-only runtime directory. Once connected,
the native addon reads the peer UID from that same open socket using Linux `SO_PEERCRED` or macOS
`getpeereid`. The UID must match before the client sends the Vivido hello or either vvmux preface.
A mismatched UID, unavailable credentials, missing runtime descriptor or unsupported platform
fails with `AutomationError` code `endpoint_unsafe`. Discovery keeps its separate PID/birth checks.

## Discovery and secrets

By default, discovery reads `VIVID_ENDPOINT_CONTROL`, optional interactive/realtime/bulk endpoint
variables, and `VIVID_ROOT_SECRET`. Explicit values are options. Secrets and channel tags are absent
from handle representations and errors, and `Session` exposes no accessor for its channel key.

Passing `rootSecret` as an option puts the value through JavaScript, where the environment form
does not; prefer the environment.

## From 1.5

Version 2.0 replaces the old subprocess wrapper. See
[MIGRATING-node-1.5-to-2.0.md](docs/MIGRATING-node-1.5-to-2.0.md).

## Current limits

Pane overlays expose native asynchronous `OverlaySession` / `OverlayWindow` handles, retained
images, typed Canvas builders, and asynchronous event iteration. Overlay revisions and hit IDs
use `bigint`. See the [overlay API and validation guide](docs/OVERLAYS.md#python-and-typescript).
These APIs target direct Vivido connections; terminating SDK presenters reject the profiles.

The preview wrapper declares exact-version optional addons for macOS, Linux and Windows
on arm64 and x64. The Linux package also specifies glibc or musl. Local release candidates
can be installed from a matching pair of tarballs. For a source build, use the matching
sibling `vivid_protocol` revision. Run `npm ci` followed by `npm run build:debug`.
If npm 11 reports missing unpublished addon packages during checkout setup,
`npx --yes npm@10.9.9 ci` installs the locked build dependencies. On arm64 Alpine,
set `CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER=cc` for the build.

Lease IDs, session metadata, resource contracts, control payload keys and unsigned scalar values
use `bigint`. Lease options also accept safe integer numbers. Use `bigint` for timed-media packet
IDs, durations and signed microsecond timestamps. Legacy number-typed results support safe
integers and reject an out-of-range result.

Mint a lease with `lease.createSessionLease` and call `await grant.activation.prepare(options)`
followed by `await grant.activation.connect()`. For a resumable session, request
`CLEANUP_SUSPEND_ON_UNCLEAN_LOSS` and positive `disconnectGraceUs`. Call
`await lease.prepareResume(session)` before unclean loss. `session.disconnect()` drops the transport
without GOODBYE. Prepare and connect the credential, then call `resumed.adoptSurface(surface)`
and `resumed.adoptTrack(track)` before querying retained state. A prepared credential may retry
transport failures within its original deadline. Authentication bytes stay in the native addon.

## Qualifying native packages

To install the local 2.0.0 release candidates on GNU/Linux x64, run this in an empty npm project.
Set `packages` to the directory containing both tarballs. Other targets use the matching addon
suffix from the wrapper's `optionalDependencies`.

```sh
npm install --offline --ignore-scripts --no-audit --no-fund \
  "$packages/vivido-vivid-sdk-2.0.0.tgz" \
  "$packages/vivido-vivid-sdk-linux-x64-gnu-2.0.0.tgz"
```

Run `npm run build` on the target machine, then `npm run test:packed`. One clean project installs the wrapper and target addon from local tarballs offline. Another requests just the wrapper by name from a loopback registry serving those tarballs. The latter checks that npm selected the native package as an optional dependency. Both exercise a producer and presenter with exact pixels and install scripts disabled. A wrapper-only negative control checks the missing-addon diagnostic.

To retain the tarballs, run `npm pack --pack-destination DIR` and `npm run pack:native -- DIR` with an existing output directory. Both package versions must match. On Linux the addon name also identifies the C library (`gnu` or `musl`). Public registry availability is independent of local packaging.

To verify saved archives, run `npm run test:packed -- --from DIR`. Put the wrapper and native tarballs in the same directory. The test serves their manifests to a loopback registry, installs the wrapper by name, and checks which native package npm placed on disk. Add `--bun --deno` to load that installation with both runtimes.

For a release candidate, use npm 11 on Node 24 to write the shared lock. Each clean consumer can then use that exact file on its own OS, CPU and libc. Keep the wrapper and all eight native archives together. The release check requires the wrapper to declare every supported target and each native archive to declare the OS, CPU and Linux libc in its package name. npm 10.9.4 can read the shared lock. Its lock writer omits the Linux libc constraints.

```sh
npm run test:packed -- --from DIR --all-targets --write-lock candidates.lock
npm run test:packed -- --from DIR --all-targets --verify-lock candidates.lock
```

For a Windows GNU cross-build, set `LIBNODE_PATH` to a directory containing the target architecture’s MSYS2 `libnode.dll` and `libnode.dll.a`. The locked napi-rs build script looks for these files at build time. The addon resolves Node-API functions from the running executable. The LLVM-MinGW build also links the toolchain’s static unwind library. The resulting npm package can load in stock Windows Node without installing either DLL separately.

The Node workflow builds the GNU, musl, macOS and Windows packages on arm64 and x64. Each consumer verifies the archive integrity and captures a pixel with the installed SDK. [Node packaging workflow](.github/workflows/node.yml)
