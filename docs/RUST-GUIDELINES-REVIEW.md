# Rust guidelines review

This review checks the Rust crate against Microsoft's Pragmatic Rust Guidelines for applications,
libraries, and performance (reviewed 2026-10-07). Commit `e542154` fixed the findings that did not
change the public API: `Debug` on every public type, with redacted output for types that hold
secrets; presenter items re-exported by name instead of by glob; the polling in `wait_for_rate`
and in the microphone write watchdog; and lint `allow`s converted to `expect`s with reasons. A
follow-up raised `rust-version` to 1.95, because the crate already used `Atomic*::try_update`,
which became stable in that release. A later change fixed the performance and resilience findings
that did not need an API change: the send path, track waits, and microphone packet numbering. The
open findings follow, most important first. Guideline IDs such as `M-STRONG-TYPES` name the rule
each one comes from.

The application guidelines do not apply to this crate. It is a library, it uses no
application-level error crate, and the allocator and `target-cpu` rules only apply to binaries.

## Verification gate

The historical presenter-only overlay warnings no longer reproduce. On November 27,
`cargo clippy --features presenter --all-targets -- -D warnings` passed on macOS arm64.

## API design (breaking changes)

**Identifiers are bare `u64`s (M-STRONG-TYPES, M-INIT-CASCADED).** Several public functions take
two or more raw IDs in a row, and the compiler cannot catch them being swapped:

- `TerminalPlacement::node(node_id, surface_context_id, surface_id)`
- `TrackBuilder::detached(context_id, surface_id, slot, mode, lane)`
- `InputBindingGuard::enable_for_context(context_id, surface_id, ...)` and `FileDropBindingGuard::enable`
- `TrackChannel::send_raster_delta(epoch, frame_id, base_frame_id, ...)`

The repository treats the complete owner/context/surface/track tuple as identity. That makes a
transposed ID an ownership bug, not just a wrong value. The fix is to pass newtypes, or the
existing `TrackAddress`-style tuples, instead of loose integers. Several of these functions also
carry `expect(clippy::too_many_arguments)` for the same reason.

**Errors are `io::Error` with string messages (M-ERRORS-CANONICAL-STRUCTS).** About 410 functions
return `io::Result`. The only typed errors are `PresenterError` and `TrackLostError`, and
`presenter_error` wraps them in `io::Error::other`, so callers have to downcast to reach them.
`PresenterError` has public fields and no backtrace. Moving to per-area error structs with `is_*`
helpers would change every signature, so it is only worth doing if callers need to branch on
causes they can't reach today.

**Builder conventions (M-INIT-BUILDER).** `SessionLeaseBuilder::new` and `TrackBuilder::new` are
public constructors on the builder itself. The guideline wants `SessionLease::builder(...)` and
`Track::builder(...)`, with the required parameters passed when the builder is created.

## Performance

`benches/send.rs` measures one send of each media kind against an offline session, reporting time,
allocations, and allocated bytes per send (`cargo bench --bench send`). The send path no longer
clones the track configuration or the track state per record, and writes raw raster frames, video
packets, and audio packets as a prefix followed by the caller's bytes, so they allocate nothing.
Track waits park on a condition variable that every mutation they read wakes, with a 100 ms recheck
only as a backstop.

**Raster send allocations (M-MEM-REUSE).** The codec validates all rectangles and lengths
before sending, then supplies the header and overwrite payloads separately. Raw payloads
borrow the caller's pixels. An adaptive record keeps zstd only when its aggregate encoded
size is smaller. A 720p single-overwrite send used one Rust allocation (3,700,800 bytes)
for flat and random pixels, down from seven (7,387,976 and 11,074,113 bytes). Adaptive full
frames also used one allocation and copy-only deltas used zero. Each zstd overwrite still
needs its own compressed workspace. The benchmark counts Rust allocations and excludes
allocations internal to the native zstd library.

**Retained raster memory (M-MEM-REUSE).** The presenter reserves active canvas geometry
across owners when a raster track is created. Capture and projection share immutable pixels.
A full replacement or delta reuses exclusive storage, while readers holding an older generation
keep that backing alive. Validation and retention decode each frame once. Across two concurrent
1024×1024 tracks with reused local IDs, 24 variable-size zstd overwrites allocated 59,229,625
Rust heap bytes cumulatively, down from 90,339,721. Active pixel storage stayed at 8 MiB.
Keeping one prior generation per owner across an update added 8 MiB.
[Native regression](../tests/retained_raster_memory.rs)

**Remaining polling loop (M-THROUGHPUT).** `accept_loop` in `presenter/service.rs` sleeps 10 ms
whenever `accept` returns `WouldBlock`. Custom nonblocking listeners without a shutdown hook use this fallback. The SDK and vvmux
socket listeners park on native readiness and wake when their presenter shuts down.

## Documentation

The default native-media build with `presenter,testing` now passes both public API
documentation lints. The starting audit reported 242 missing error sections and 44 missing
panic sections. The documented contracts distinguish rejected requests, expired waits,
backpressure and stale ownership from ordinary empty results. Check this feature set with:

```sh
cargo clippy --features presenter,testing --lib -- -D warnings \
  -D clippy::missing_errors_doc -D clippy::missing_panics_doc
```

The September review counted 18 production `.unwrap()` or `.expect()` calls in
`src/presenter/service.rs`. The integrated baseline at `106e8b3` contained 31.
Lane authentication and establishment retry now retain the checked session borrow.
Scene commit checks the next revision before mutating nodes. Its two-owner regression
preserves the original node when the revision is exhausted and lets the peer delete its
own same-ID node. The remaining lookups depend on owner validation under the presenter
lock. Media admission repeats the check after a condition-variable wait may release that lock.

## Deliberate deviations

These differ from the guidelines on purpose and should stay unless the reason changes.

- **Flat crate root (M-BALANCED-MODULES).** About 150 items are re-exported at the root so that
  producers keep using paths like `vivid_sdk::Session`. The crate docs record this choice.
- **Re-exports from `vivid_protocol` (M-FOREIGN-REEXPORTS).** The two crates belong to the same
  Vivid stack, which is the guideline's umbrella-crate exception.
- **The `testing` feature name (M-TEST-UTIL).** The guideline suggests `test-util`. Renaming it
  would touch every consumer's manifest for a cosmetic gain.
