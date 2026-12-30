//! Browser and session management on top of jx-process / jx-cdp.
//!
//! Ownership:
//! - [`browser::Browser`] manages isolated Chromium sessions in parallel.
//! - [`session::Session`] owns one isolated browser context (its own tabs).
//! - [`page::Page`] owns one CDP target connection.

pub mod a11y;
pub mod actions;
pub mod browser;
pub mod checkpoint;
pub mod compat;
pub mod emulation;
pub mod extract;
pub mod form;
pub mod page;
pub mod recording;
pub mod session;
pub mod tabs;
pub mod takeover;
pub mod visual;
pub mod watch;

pub use browser::{Browser, BrowserHandle, SessionHandle};
pub use page::{DialogPolicy, LoadState, Page, SelectorState};
pub use session::{Session, SessionOptions};
pub use tabs::PopupPolicy;
