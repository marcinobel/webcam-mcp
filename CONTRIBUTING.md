# Contributing

For the tool surface, behavior notes, and registration, see `README.md`.

## Requirements

- macOS 14+ (the server is AVFoundation-only; Linux/Windows are not supported).
- Rust 1.89+ (`rust-version` in `Cargo.toml`).
- A camera for the hardware suites; the built-in camera is enough for most
  checks, an EMEET S600 is used by the tests that assert 720p/1080p formats.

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
cargo test --test backend_hardware -- --ignored --nocapture --test-threads=1
cargo test --test mcp_stdio -- --ignored --nocapture --test-threads=1
```

## CI

GitHub Actions runs three jobs on every push to `main` and on every pull request:

- `check` on `macos-15`: `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test`, and `cargo build --release`.
- `msrv` on `macos-15`: `cargo check --locked` with Rust 1.89.0. This job enforces the MSRV
  declared by `rust-version` in `Cargo.toml`.
- `deny` on `ubuntu-latest`: `cargo deny check` for advisories, bans, licenses, and sources.
  Documented advisory ignores live in `deny.toml`.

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
