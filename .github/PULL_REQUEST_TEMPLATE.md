## What changed

<!-- One or two sentences. Link the issue if there is one. -->

## Why

<!-- The agent workflow or bug this addresses. -->

## Verification

<!-- Paste real results, not intentions. -->

- [ ] `cargo build --workspace` (before testing — MCP e2e drives the built binary)
- [ ] `cargo test --workspace`
- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] Real-Chromium tests run (or explicitly skipped, with the reason)

## Rules check

- [ ] No security default weakened (SSRF policy, Fetch interception, download denial, isolation, redaction)
- [ ] No mock implementation behind a production API; unbuilt behavior is documented as unbuilt
- [ ] Performance claims are measured, with before/after on the same host/harness
- [ ] Inputs from pages/clients/config are bounded with a fail-closed path
