# Vendored crates

Two crates are vendored with minimal, documented patches. Both are Apache-2.0
(the upstream license headers are kept in the source files).

## `nokhwa` 0.10.11

`src/backends/capture/avfoundation.rs`:

- `flume::unbounded()` → `flume::bounded(2)`.

Why: the AVFoundation backend copies every frame into a `Vec` and queues it; the
queue is only drained by `Camera::frame()`. A warm session that is idle (the
server's core feature) therefore grows memory at the frame rate — measured
~130 MB/s for 1080p YUYV, i.e. gigabytes within a minute. Two slots are enough
for the `recv` + `drain` consumer in `Camera::frame()`.

## `nokhwa-bindings-macos` 0.2.4

`src/lib.rs` (frame callback):

- `Sender::send(...)` → `Sender::try_send(...)` (drop the frame when the queue is
  full).

Why: a blocking send would stall the AVFoundation delegate queue while nobody
consumes frames, and `stop_stream` can wait on that queue. Dropping is safe: the
consumer always takes the newest queued frame and drains the rest.

## Removing the patch

Delete the `[patch.crates-io]` block in `Cargo.toml` and the `vendor/`
directory once upstream bounds the queue (or when the backend is replaced by a
native AVFoundation implementation).
