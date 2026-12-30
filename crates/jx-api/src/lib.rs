//! HTTP and WebSocket API service for JX Browser.
//!
//! Exposes the same browser operations as the MCP server over a plain REST
//! interface, plus a WebSocket event stream, so agents and SDKs can drive the
//! engine over the network instead of stdio.
//!
//! ```text
//! jx-browser serve --addr 127.0.0.1:8080 --token "$JX_API_TOKEN"
//! curl -s -H "Authorization: Bearer $JX_API_TOKEN" http://127.0.0.1:8080/v1/status
//! ```
//!
//! The service is synchronous and thread-per-connection by design: no async
//! runtime, no TLS (terminate that in front), and one browser process shared by
//! all sessions.

pub mod auth;
pub mod events;
pub mod http;
pub mod mcp_http;
pub mod router;
pub mod server;
pub mod ws;

pub use http::{Request, Response};
pub use router::Api;
pub use server::{request_shutdown, serve, serve_on, shutdown_requested, ServerConfig};
