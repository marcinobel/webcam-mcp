# Security policy

## Supported versions

The latest published `0.1.x` release receives fixes. No release has been published yet;
until then, fixes land on `main`. Pre-release tags are not supported.

## Reporting a vulnerability

Report privately through GitHub's
[private advisory reporting](https://github.com/marcinobel/webcam-mcp/security/advisories/new).
Do not open a public issue for a security problem.

Include the macOS version, camera model, `webcam-mcp --version`, the error code
from the tool response, and a minimal reproduction. Never attach a capture that
contains a person; a synthetic test chart or a redacted frame is enough.

## Scope

This project opens cameras, writes PNGs under the configured captures
directory, and runs as a local stdio MCP server. It has no network listener and
no telemetry. Relevant reports include:

- escaping the captures directory or the capture file-stem validation;
- reading or writing files outside the configured config/captures roots;
- camera permission or TCC bypasses;
- control-write paths that can crash the process or corrupt device state;
- audit-log content leaking image data or secrets;
- dependency vulnerabilities reachable from the server.

Out of scope: the MCP client's own handling of images once they leave the
server, and physical access to the camera.
