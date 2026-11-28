# Migrating `@vivido/vivid-sdk` from 1.5 to 2.0

Version 2.0 replaces the package's implementation. The 1.5 package did not speak Vivid: it spawned
the `vivi` binary and let that process do the work, which meant a Vivid producer had to be
installed beside it and the package's API could only be as rich as the CLI's flags. 2.0 is a
napi-rs addon over the Rust SDK, so the protocol is in-process and the API is the SDK's.

## What stays

`PaneSession` keeps its method names and signatures. The common case — show an image in a pane —
is a one-line change, or no change at all beyond the version:

```js
import { PaneSession } from "@vivido/vivid-sdk";

const pane = await PaneSession.connect();
await pane.showRgba(width, height, rgba);
await pane.showEncodedImage(png);
await pane.clear();
await pane.close();
```

`from_env` is now `connect`, and every method is asynchronous.

## What is gone

The package no longer runs a subprocess, so the things that described one are gone:

| 1.5 | 2.0 |
|---|---|
| `viviPathFromEnv(env)` | removed — there is no binary to locate |
| `VVMUX_VIVI_BIN`, `VVMUX_VIVI_PROTOCOL_VERSION` | not read |
| `pane.active` (the child process) | removed — there is no child |
| `ShowOptions.zoom` | removed — zoom was a `vivi` flag |
| `ShowOptions.inline`, `ShowOptions.noWait` | removed for the same reason |

A capability passed through `VVMUX_VIVI_BIN`'s environment now reaches the SDK through the
standard discovery variables (`VIVID_ENDPOINT_*`, `VIVID_ROOT_SECRET`), read on the Rust side
rather than in JavaScript.

`ShowOptions` is replaced by `PaneImageOptions { title, columns, rows, textLayer }`, which is what
the pane actually takes.

## What is new

The rest of the SDK: session events, queries, timed playback, scene nodes, input lanes, file
drop, session leases, media resources, and the presenter role. See `README-typescript.md`.

## Platform support

The JavaScript wrapper requires a native addon matching its platform, CPU and Linux libc.
Local tarballs passed clean installs on macOS arm64 and on both GNU and musl Linux arm64
with Node 20, 22 and 24, Bun and Deno. Public npm metadata for `@vivido/vivid-sdk`
returned 404 on 2026-11-27. See the [TypeScript guide](../README-typescript.md) for
tested runtime versions and instructions for installing a local package.

### Timed media and microphone values

Packet IDs, durations and signed PTS/DTS inputs accept `bigint` or a safe integer
`number`. Use microseconds for timestamps and durations. Timed sends return a
`bigint` record sequence. The channel chooses the next packet ID from the track’s
current sequence when the caller omits it, including after an explicit ID.

`Session.queryTrack()` returns a typed `TrackStatus`. Its 64-bit IDs, revisions,
counters and timestamps are `bigint`; its 32-bit media epoch remains a number.
Playback hold identities, serial, reasons and position timestamps are also
`bigint`. Compare these fields with literals such as `0n`, and convert to a
decimal string when serializing them to JSON. Microphone packets returned by
`TrackChannel.takeAudioInput()` carry a `bigint` packet ID and signed PTS.

### Lease credentials and wire integers

`lease.createSessionLease()` returns an opaque `activation` object. The previous hexadecimal
secret field has been removed. `lease.prepareResume()` returns the same handle type, bound to
the original context, lease, session and generation. Call `await handle.prepare(options)` once
and `await handle.connect()` to open a session. A worker that explicitly relinquishes its
transport for later resume calls `session.disconnect()`; `session.close()` sends a clean GOODBYE.
Adopt the previous surface first, followed by its tracks. Handles can only be used within the
process holding the credential.

Compare identifiers, revisions and unsigned control payload scalars using bigint literals such
as `1n`. Protocol map keys also use bigint. Lease input accepts a safe number or bigint.
Use decimal strings for JSON interchange and convert them with `BigInt` when reading. A
local wait uses milliseconds; lease activation and disconnect windows use microseconds.
