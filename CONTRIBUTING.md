# Contributing

## Build and test

```bash
cargo build --workspace   # first: MCP e2e drives target/debug/jx-browser
cargo test --workspace    # real-Chromium tests skip without a browser;
                          # set JX_BROWSER_EXECUTABLE/JX_HEADLESS_SHELL to run them
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

SDK checks:

```bash
(cd packages/typescript-sdk && npm ci && npm test)
(cd packages/python-sdk && python3 -m venv .venv && . .venv/bin/activate && pip install -e . pytest && pytest -q)
```

## Rules

- Never report a test as passing without running it; browser tests must skip
  explicitly when no browser is installed.
- No mock implementations behind production APIs. If something is not built,
  it is documented as not built (see README status).
- Every performance claim comes with a reproducible benchmark.
- OS-specific code goes in `jx-platform`; `cfg(unix)` signal/suspend
  paths in the CLI/session layers are the documented exception.
- Never weaken security defaults to make a test pass; allowlist the
  test origin explicitly instead. Bounded inputs everywhere: queues,
  lines, frames, threads, tabs, payloads.
- Version bumps are shared across the workspace and both SDKs, with a
  CHANGELOG entry.
- Page content is untrusted: never evaluate page-provided strings as code,
  never log credentials.
- New public types get serde round-trip tests; new policy logic gets tests for
  both the allow and deny paths.
