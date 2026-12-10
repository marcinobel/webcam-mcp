## What changed

<!-- One or two sentences. Link the issue if there is one. -->

## Why

<!-- The user-visible problem or the invariant this protects. -->

## Verification

- [ ] `cargo fmt --check`
- [ ] `cargo clippy --all-targets -- -D warnings`
- [ ] `cargo test`
- [ ] `cargo test --test backend_hardware -- --ignored --test-threads=1` (camera attached)
- [ ] `cargo test --test mcp_stdio -- --ignored --test-threads=1`

## Privacy

- [ ] No capture containing a person is committed or attached.
- [ ] No new network egress, telemetry, or image content in the audit log.
