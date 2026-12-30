//! DOM and accessibility inspection.
//!
//! Two layers:
//! - `dom`: HTML/text/attribute extraction through `Runtime.evaluate`.
//! - `snapshot`: the interactive-element snapshot with stable `ref`s and the
//!   multi-strategy locator engine.

pub mod dom;
pub mod snapshot;

pub use dom::{get_html, get_text, query_all, query_one, QueryResult};
pub use snapshot::{
    build_snapshot, resolve_locator, resolve_locator_any, resolve_locator_wait, ElementSnapshot,
    LocatorOutcome,
};
