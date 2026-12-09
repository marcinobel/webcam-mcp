# Vendored crates

Two crates are vendored with minimal, documented patches. Both are Apache-2.0
(the upstream license headers are kept in the source files).

## `nokhwa` 0.10.11

`src/backends/capture/avfoundation.rs`:

- `flume::unbounded()` → `flume::bounded(2)` (the callback's non-blocking send lives in
  `nokhwa-bindings-macos`, below).
- `open_stream` applies the requested `activeFormat` **after**
  `AVCaptureSession::start()`, and no longer calls `refresh_camera_format()`
  before opening.
- `frame()`/`frame_raw()` use `recv_timeout(2 s)`; a timeout maps to
  `ReadFrameError("timeout")`.
- `Camera` stops its stream on `Drop` (best effort, no panic).

Why: the AVFoundation backend copies every frame into a `Vec` and queues it; the
queue is only drained by `Camera::frame()`. A warm session that is idle (the
server's core feature) therefore grows memory at the frame rate — measured
~130 MB/s for 1080p YUYV, i.e. gigabytes within a minute. Two slots are enough
for the `recv` + `drain` consumer in `Camera::frame()`.

The session preset overrides the device format on `commitConfiguration` (the
default preset is 1080p), so applying the format before the session starts is
silently undone — every capture came back 1920×1080 regardless of the request.
The proven recipe (`capture.swift`) sets `activeFormat` while the session is
running. The unbounded `recv()` also meant an unplugged or stalled camera could
block a capture task forever; the pipeline owns retry/deadline policy, so the
read itself must time out.

## `nokhwa-bindings-macos` 0.2.4

`src/lib.rs`:

- Frame callback: `Sender::send(...)` → `Sender::try_send(...)` (drop the frame
  when the queue is full).
- `AVCaptureDevice::lock()` records that the lock was taken; `set_all` releases
  it on every path (`set_all_locked` does the work).
- `nsstr_to_str` and `active_format` return an error/empty string instead of
  dereferencing nil when the device is disconnected.
- `Camera::drop` (above) relies on `unlock()` actually releasing the lock.

Why: a blocking send would stall the AVFoundation delegate queue while nobody
consumes frames, and `stop_stream` can wait on that queue. Dropping is safe: the
consumer takes the oldest queued frame (FIFO) and drains the rest.

Upstream never set the `locked` flag, so `unlock()` was a no-op: the device
stayed locked for the process lifetime, and a second `set_all` could not take
the lock. A disconnected device hands back nil objects; `CStr::from_ptr(null)`
is UB, and an abort inside an Objective-C callback is not recoverable.

## Removing the patch

Delete the `[patch.crates-io]` block in `Cargo.toml` and the `vendor/`
directory once upstream fixes the queue, the format ordering, the read timeout,
and the lock bookkeeping (or when the backend is replaced by a native
AVFoundation implementation).
