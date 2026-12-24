# @jx-browser/shared-types

Wire types shared by the JX Browser engine, MCP server, and SDKs.
Field names match the Rust serialization (snake_case) exactly; see
`crates/jx-core/src/types.rs` in the
[main repository](https://github.com/jacxishipping/jx-browser).

The TypeScript SDK bundles a copy of these types so it can ship with
zero runtime dependencies; this package is the canonical copy — keep
the two in sync. Apache-2.0.
