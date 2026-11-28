# Cross-language conformance

Build the Python extension, Node addon and Lua module for the interpreter you will run. From the SDK checkout, run:

```sh
VIVID_CONFORMANCE_PYTHON="$PWD/.venv/bin/python" npm run test:conformance
```

The runner builds its Rust client and private input presenter with Cargo. To check installed packages on a machine without a compiler, build both examples for the consumer platform on the build machine:

```sh
cargo build --locked --release --features testing --example conformance --example conformance-input-host
```

Copy the two executables to one directory and the `conformance/` scripts to the consumer. Set `VIVID_CONFORMANCE_BIN_DIR` to the directory containing the executables and run `node conformance/compare.mjs` with the installed runtime paths described below. Each language gets a fresh authenticated desktop lane and starts a separate terminating presenter on loopback.

| Scenario | Independent expectation |
| --- | --- |
| Constants and validation | A 20 ms microphone packet at 48 kHz mono s16LE is 1,920 bytes. Zero and oversized raster widths fail. |
| Presentation | The single retained layer contains sixteen exact RGBA bytes. Closing the producer removes the layer. |
| Desktop input | A keyboard grant enables exactly class 1. An unsolicited reset names the original epoch, grant, context, surface and surface generation. A later disable grants no classes. |
| Timed audio | A dry-run timed Opus track accepts play and pause. Flush advances the epoch to 1 and rejects reuse. Recovery advances generation 1 to 2, preserving the packet sequence from `9007199254740993` to `9007199254740994`. |
| Lease on Vivido | Lease `9007199254740993` activates, reconnects with the same session ID and next generation, adopts the previous surface and track, and rejects the retired credential. |
| File transfer on Vivido | Each producer accepts an 8 KiB file with one record of credit. Withdrawing future offers preserves the accepted state and the original transfer. The first 4 KiB record contains 4,080 known payload bytes at offset zero. The producer releases the stream and cancels the drop. The presenter reports state 5 and zero committed bytes. |

The last two scenarios require a local Vivido executable supporting foreground headless panes, `msg drop-file`, and `file-drop-withdraw-v1`. The runner uses a sibling `../vivido/target/debug/vivido` when present. Set `VIVID_CONFORMANCE_VIVIDO` to require a specific product executable. Standalone checkouts without that executable print an explicit skip. The host creates a private directory for each binding and removes the sample, report and sockets on exit.

`VIVID_CONFORMANCE_PYTHON` selects the Python interpreter. The default is `uv run python`. `VIVID_CONFORMANCE_LUA` selects Lua, defaulting to LuaJIT. The staged module defaults to `lua/?.so` on Unix and `lua/?.dll` on Windows. Set `VIVID_CONFORMANCE_LUA_CPATH` to the installed rock’s module path and `VIVID_CONFORMANCE_JS_ENTRY` to the installed wrapper’s absolute module path to check publication artifacts.

Native Node and Python readers verify that their respective runtimes make progress while an input grant or file read is pending. The slow transfer receiver holds further credit, rejects a concurrent second read, and releases the first read by closing the local stream. The binding unit suites also check idle expiry, closure during a parked session, channel or presenter wait, and a single terminal event after peer shutdown. Lua exposes synchronous waits with finite deadlines. Its conformance run exercises the same data and state transitions sequentially.

`compare.test.mjs` includes shared-wrong-report cases for each workflow. Large fixture IDs are decimal strings in the JSON reports. Changes to reported behaviors need matching independent expectations and mutation tests in the comparator. The timed scenario exercises producer bookkeeping offline. Device playback and real-pane renderer pixels have separate qualification gates.
