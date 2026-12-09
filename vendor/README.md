# Vendored crates

Two crates are vendored with minimal, documented patches. Both are Apache-2.0
(the upstream license headers are kept in the source files).

## `nokhwa` 0.10.11

`src/backends/capture/avfoundation.rs`:

- `flume::unbounded()` → `flume::bounded(1)` (the callback's non-blocking send lives in
  `nokhwa-bindings-macos`, below).
- `open_stream` applies the requested `activeFormat` **after**
  `AVCaptureSession::start()`, and no longer calls `refresh_camera_format()`
  before opening.
- `frame()`/`frame_raw()` use `recv_timeout(2 s)`; a timeout maps to
  `ReadFrameError("timeout")`.
- `Camera` stops its stream on `Drop` (best effort, no panic).
- `open_stream` and `stop_stream` run inside an `objc::rc::autoreleasepool`
  (`objc` is a macOS-only dependency). AVFoundation autoreleases internal
  references to the session, input, and output; blocking worker threads have
  no pool, so without this the input/output outlive the session.
- `stop_stream` tears down whatever exists instead of returning early when
  `is_stream_open()` is false (an interrupted or already-stopped session can
  still have an attached input/output and queued callbacks): detach the
  delegate, `stopRunning`, remove output/input under
  `beginConfiguration`/`commitConfiguration`, drain the delegate queue, then
  clear the fields. `open_stream` does the same on its post-start format
  failure path.

Why: the AVFoundation backend copies every frame into a `Vec` and queues it; the
queue is only drained by `Camera::frame()`. A warm session that is idle (the
server's core feature) therefore grows memory at the frame rate — measured
~130 MB/s for 1080p YUYV, i.e. gigabytes within a minute. One slot is enough
for the `recv` + `drain` consumer in `Camera::frame()`: a flush empties it, and
the next grab is newly delivered.

The session preset overrides the device format on `commitConfiguration` (the
default preset is 1080p), so applying the format before the session starts is
silently undone — every capture came back 1920×1080 regardless of the request.
The proven recipe (`capture.swift`) sets `activeFormat` while the session is
running. The unbounded `recv()` also meant an unplugged or stalled camera could
block a capture task forever; the pipeline owns retry/deadline policy, so the
read itself must time out.

The teardown order and the pool are not cosmetic: measured over 100
open/close cycles, RSS stayed flat (36 → 37 MB) only with both in place.
Without the pool the input and output survive every close (~1.3 MB/cycle);
without the main run loop (below) every session survives.

## `nokhwa-bindings-macos` 0.2.4

`src/lib.rs`:

- Frame callback: `Sender::send(...)` → `Sender::try_send(...)` (drop the frame
  when the queue is full).
- `AVCaptureDevice::lock()` records that the lock was taken; `set_all` releases
  it on every path (`set_all_locked` does the work).
- `set_all_locked` matches resolution + FourCC + a frame-rate range that
  contains the requested rate as one tuple, stops at the first full match, and
  sets the exact duration (the range's endpoint value, or `1/fps` inside a
  continuous range). It prefers the bi-planar `420v` variant when a camera
  exposes both `420v` and packed `yuvs` under the same `FrameFormat`.
- `nsstr_to_str` and `active_format` return an error/empty string instead of
  dereferencing nil when the device is disconnected.
- `Camera::drop` (above) relies on `unlock()` actually releasing the lock.
- ObjC ownership is explicit: `AVCaptureSession`, `AVCaptureDeviceInput`, and
  `AVCaptureVideoDataOutput` release their `alloc`/`init`/`new` +1 in `Drop`
  (the session stops `Running` first); `AVCaptureDevice::from_id` retains the
  autoreleased `deviceWithUniqueID:` result and `Drop` unlocks and releases
  it; `AVCaptureVideoCallback` releases the delegate and
  `dispatch_release`s the queue.
- The callback delegate stores one strong `Arc<Sender>` in its `_arcmutptr`
  ivar (`Arc::into_raw(Arc::clone(...))`), borrows it in the sample-buffer
  callback, and drops it in `dealloc`. No per-frame `Arc::from_raw` +
  `mem::forget`.
- `remove_delegate()` sends `setSampleBufferDelegate:nil queue:NULL`;
  `wait_until_idle()` posts a no-op through `dispatch_sync_f` on the serial
  delegate queue so no in-flight callback can outlive the delegate.
- `autoreleasepool` wraps `query_avfoundation`, `from_id`,
  `supported_formats`, `set_all_locked`, `active_format`,
  `AVCaptureDeviceInput::new`, and `set_frame_format`; the `str_to_nsstr` +1
  strings used as KVC keys and device-type constants are released explicitly.
- `AVCaptureDevice::responds_to` probes the ObjC selector table; `get_controls`
  checks each control group (`focus`, POI, manual focus, exposure, bias,
  duration, ISO, aperture, white balance, gains, torch, low-light, zoom,
  distortion) before reading it and omits groups the device does not
  implement.

Why: `AVCaptureDeviceInput`/`AVCaptureVideoDataOutput` autorelease internal
references when attached to a session. On a blocking thread with no pool they
never deallocated, so every open/close leaked an input, an output, and the
output's pixel-buffer pool (measured ~1.3 MB per cycle; pure Swift reproduces
the same lifetime). `AVCaptureSession` is different: its teardown is delivered
to the main run loop, which a stdio server must pump itself (see
`src/main.rs::main_run_loop`). With both fixes the 100-cycle RSS test is flat.

Why: upstream kept scanning after a dimension match, so a later format could
be paired with an earlier format's range; it also ignored the FourCC and set
the range's maximum rate regardless of the request. Packed `yuvs` buffers can
carry row padding that the RGB converter does not expect, so the bi-planar
variant is preferred when both are offered under `FrameFormat::YUYV`.

Why: a blocking send would stall the AVFoundation delegate queue while nobody
consumes frames, and `stop_stream` can wait on that queue. Dropping is safe: the
consumer takes the oldest queued frame (FIFO) and drains the rest.

Upstream never set the `locked` flag, so `unlock()` was a no-op: the device
stayed locked for the process lifetime, and a second `set_all` could not take
the lock. A disconnected device hands back nil objects; `CStr::from_ptr(null)`
is UB, and an abort inside an Objective-C callback is not recoverable.

## macOS main run loop

`AVCaptureSession` finishes its teardown on the main run loop. A stdio MCP
server has no AppKit run loop, so `src/main.rs` pumps one non-blocking turn
(`CFRunLoopRunInMode`) every 100 ms from the tokio root future, which
`#[tokio::main]` polls on the main thread. Without it every closed session
stays alive; with it, sessions deallocate within one turn. This is also why
the leak tests measure the spawned `serve` binary rather than the test
process: libtest runs tests on worker threads, which cannot pump the main
run loop.

## Removing the patch

Delete the `[patch.crates-io]` block in `Cargo.toml` and the `vendor/`
directory once upstream fixes the queue, the format ordering, the read timeout,
and the lock bookkeeping (or when the backend is replaced by a native
AVFoundation implementation).
