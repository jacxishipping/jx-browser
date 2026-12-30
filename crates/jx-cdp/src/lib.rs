//! Chrome DevTools Protocol client.
//!
//! Implements the small part of RFC 6455 needed to talk to Chromium's
//! DevTools WebSocket endpoint (text frames, masking, ping/pong, close),
//! plus a JSON-RPC style `call`/event-queue on top of it.
//!
//! Blocking by design: the process manager runs one thread per browser, so a
//! simple blocking client with read timeouts is sufficient and keeps the
//! dependency graph small.

pub mod cdp;
pub mod http;
pub mod pipe;
pub mod ws;

pub use cdp::{CdpConnection, CdpEvent, CdpTarget, InterceptorCommand};
pub use pipe::{PipeEndpoint, PipeHub};
pub use ws::{Frame, Opcode};
