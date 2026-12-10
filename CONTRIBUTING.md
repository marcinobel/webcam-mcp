# Contributing

## Requirements

- macOS 14+ (the server is AVFoundation-only; Linux/Windows are not supported).
- Rust 1.89+ (`rust-version` in `Cargo.toml`).
- A camera for the hardware suites; the built-in camera is enough for most
  checks, an EMEET S600 is used by the tests that assert 720p/1080p/4K formats.

## Build and test

```bash
cargo build
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Hardware and end-to-end suites are `#[ignore]`d because hosted runners have no
camera and no TCC grant. Run them locally, serially, before a release:

```bash
cargo test --test backend_hardware -- --ignored --test-threads=1
cargo test --test mcp_stdio -- --ignored --test-threads=1
```

## Vendored crates

`vendor/nokhwa` and `vendor/nokhwa-bindings-macos` carry the AVFoundation
patches that make warm sessions, format selection, and teardown correct. Read
`vendor/README.md` before touching them. Do not upgrade nokhwa blindly: rebase
the patches, run the hardware suite, and re-measure the 100-cycle RSS test.

## Privacy rules

- Never commit `samples/*.png` or any capture containing a person.
- Capture files are 0600 and the captures dir is 0700; keep it that way.
- The audit log records metadata only, never image content.
- Do not add telemetry or network egress.

## Commits and releases

Use Conventional Commits. The release process is the local `/release` skill at
`.qwen/skills/release/SKILL.md`; it covers the version bump, hardware gate,
signed tag, protected GitHub release, installer, and Homebrew formula.

Do not run `cargo publish`: the `[patch.crates-io]` path dependencies make
crates.io publishing impossible by design.

## License

Dual-licensed under MIT or Apache-2.0. By contributing you agree that your
contribution is licensed under the same terms.
