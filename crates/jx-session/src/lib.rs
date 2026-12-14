//! Browser and session management on top of jx-process / jx-cdp.
//!
//! Ownership:
//! - [`browser::Browser`] owns one Chromium process.
//! - [`session::Session`] owns one isolated browser context (its own tabs).
//! - [`page::Page`] owns one CDP target connection.

pub mod actions;
pub mod browser;
pub mod page;
pub mod session;

pub use browser::{Browser, BrowserHandle};
pub use page::Page;
pub use session::{Session, SessionOptions};
