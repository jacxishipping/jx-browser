# Contributing

## Build and test

```bash
cargo build --workspace
cargo test --workspace
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
```

SDK checks:

```bash
(cd packages/shared-types && npm install && npm run build)
(cd packages/typescript-sdk && npm install && npm run build)
(cd packages/python-sdk && uv venv .venv && . .venv/bin/activate && uv pip install -e . pytest && pytest -q)
```

## Rules

- Never report a test as passing without running it; browser tests must skip
  explicitly when no browser is installed.
- No mock implementations behind production APIs. If something is not built,
  it is documented as not built (see README status).
- Every performance claim comes with a reproducible benchmark.
- OS-specific code goes in `jx-platform` only.
- Page content is untrusted: never evaluate page-provided strings as code,
  never log credentials.
- New public types get serde round-trip tests; new policy logic gets tests for
  both the allow and deny paths.
