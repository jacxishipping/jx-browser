//! Agent permissions and session ownership.
//!
//! Every session has an owner (agent id) and a permission set. A request is
//! authorized only if the caller is the owner *or* was explicitly granted
//! access, and holds the required permission level.
//!
//! Levels are cumulative: INTERACT implies READ, ADMIN implies everything.

pub mod guard;

pub use guard::{AccessRequest, AgentGrant, Guard, Operation};
