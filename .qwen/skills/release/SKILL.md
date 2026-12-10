---
name: release
description: Cut a webcam-mcp release end to end - version bump, local hardware gate, signed tag, protected GitHub release, installer and Homebrew verification. Use when asked to release, ship, tag, or publish a new version.
priority: 10
---

# Release webcam-mcp

One release = one SemVer version, one signed annotated tag, one protected GitHub
Release with a universal macOS binary, `SHA256SUMS`, and a rendered Homebrew
formula. The tag must match `Cargo.toml`; the workflow enforces it.

Never publish from a dirty tree, never move a published tag, and never run
`cargo publish` (the `[patch.crates-io]` path dependencies make crates.io
publishing impossible by design).

## Preconditions

- On `main`, clean working tree, up to date with `origin`.
- A git remote named `origin` points at the GitHub repo. The workflows and
  `install.sh` assume `marcinobel/webcam-mcp`; if the repo lives elsewhere,
  update `install.sh`, `packaging/homebrew/webcam-mcp.rb`, `README.md`, and
  `Cargo.toml` (`repository`/`homepage`) first.
- Repository settings: the `release` environment exists with a **required
  reviewer**, and Actions are allowed to create releases.
- An EMEET S600 (or the built-in camera) is attached for the hardware gate.
  Hosted CI cannot run these tests; they are `#[ignore]`d.
- No Apple Developer account is configured. Releases are ad-hoc signed and
  attested with GitHub OIDC. See "Signing" below.

## 1. Choose the version and update the changelog

Follow SemVer. For `v0.2.0`:

1. Bump `version` in `Cargo.toml`.
2. Move the relevant `CHANGELOG.md` entries from `[Unreleased]` into a new
   `## [0.2.0] - YYYY-MM-DD` section; leave `[Unreleased]` empty.
3. Run `cargo check` so `Cargo.lock` records the new package version.
4. Update the README only if a user-facing command, flag, or requirement
   changed.

Commit this as `chore(release): v0.2.0` and push it to `main` before tagging.

## 2. Local gate (must be green)

Run from the repo root, in this order:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
cargo test --test backend_hardware -- --ignored --test-threads=1
cargo test --test mcp_stdio -- --ignored --test-threads=1
cargo build --release
```

Then a release smoke capture:

```bash
target/release/webcam-mcp capture emeet-smartcam-s600 \
  --format 1280x720 --settle 500 --out "$TMPDIR/webcam-mcp-release-smoke.png"
file "$TMPDIR/webcam-mcp-release-smoke.png"   # 1280x720 PNG
rm -f "$TMPDIR/webcam-mcp-release-smoke.png"
```

The JSON must show `"warm": false`, the requested `actual_width`/`actual_height`,
a non-null `timestamp`, and no `controls_rejected` entries you did not expect.
A cold capture with exposure lock takes at least `settle + 1000 ms` (the 1 s
post-lock delay).

Do not continue if any gate fails. Fix and re-run; do not skip the hardware
suites "just this once".

## 3. Tag and push

Use a **signed, annotated** tag on the release commit:

```bash
git tag -s v0.2.0 -m "v0.2.0"
git push origin main
git push origin v0.2.0
```

Pushing the tag triggers `.github/workflows/release.yml`.

## 4. Approve the protected release

Open the Actions run for the tag and approve the `release` environment
deployment. The job then:

1. Checks `vX.Y.Z` against `Cargo.toml`.
2. Runs `cargo test --locked`.
3. Builds `aarch64-apple-darwin` and `x86_64-apple-darwin`, combines them with
   `lipo`, and ad-hoc signs the result.
4. Packages `webcam-mcp-vX.Y.Z-macos-universal.tar.gz`, writes `SHA256SUMS`,
   and renders `webcam-mcp.rb` from `packaging/homebrew/webcam-mcp.rb`.
5. Attests build provenance with GitHub OIDC (public repositories).
6. Extracts the `## [X.Y.Z]` section from `CHANGELOG.md` and creates the GitHub
   Release with it as the notes (`--verify-tag`). A missing section fails the
   release, so step 1 is not optional.

If the workflow fails before creating the release, fix the problem, delete the
tag locally and remotely (`git tag -d vX.Y.Z && git push origin :refs/tags/vX.Y.Z`),
and tag again from the fixed commit.

## 5. Verify the published artifacts

```bash
gh release view v0.2.0
gh release download v0.2.0 --pattern SHA256SUMS --dir "$TMPDIR/rel"
cd "$TMPDIR/rel" && shasum -a 256 -c SHA256SUMS
```

Test the installer against the new tag in a throwaway prefix:

```bash
prefix=$(mktemp -d)
WEBCAM_MCP_VERSION=v0.2.0 WEBCAM_MCP_PREFIX="$prefix" sh install.sh
"$prefix/webcam-mcp" --help
```

On a public repository, verify provenance:

```bash
gh attestation verify \
  webcam-mcp-v0.2.0-macos-universal.tar.gz \
  --repo marcinobel/webcam-mcp
```

Then do one real capture through the installed binary with a temporary MCP
config or `target/release/webcam-mcp capture`; confirm the camera prompt and a
PNG. Remove the throwaway prefix afterwards.

## 6. Homebrew tap (optional, separate repository)

The release uploads a rendered `webcam-mcp.rb`. To publish it:

1. Download the asset: `gh release download v0.2.0 --pattern webcam-mcp.rb`.
2. Copy it to the tap repository as `Formula/webcam-mcp.rb`.
3. Commit, push, then verify:

```bash
brew install <owner>/<tap>/webcam-mcp
brew test webcam-mcp
brew uninstall webcam-mcp
```

Never edit the formula by hand; re-render it from the release asset so the
checksum matches the tarball.

## Signing

The release is **ad-hoc signed** (`codesign --force --sign -`) and attested by
GitHub OIDC. There is no Apple Developer ID and no notarization, matching the
8cli-style "no stored signing secrets" approach.

Consequence: macOS TCC identifies the binary by its ad-hoc signature, which
changes on every build. After an update, users may need to grant camera access
again. If a Developer ID becomes available, add a signing step (certificate in
a temporary keychain) before packaging, notarize the archive, and update this
skill and `README.md`; do not silently replace published assets.

## Rollback

- **Wrong version/tag before publication:** delete the local and remote tag,
  fix, re-tag. Never reuse a tag for a different commit once the release exists.
- **Bad asset after publication:** publish a patch release (`vX.Y.(Z+1)`).
  Do not overwrite assets: `SHA256SUMS` and the attestation are tied to the
  bytes.
- **Workflow/CI regression:** revert the offending commit on `main`, then cut a
  patch release; do not force-push `main`.

## What not to do

- Do not run `cargo publish`; crates.io is not a supported channel.
- Do not tag a dirty tree or a commit that is not on `main`.
- Do not skip the hardware and MCP-stdio suites; CI cannot run them.
- Do not commit `samples/*.png` or any capture containing a person.
- Do not add a long-lived registry or signing token when OIDC/attestations can
  do the job.
