//! Browser feature: capture links and resolve address-bar input for the embedded webview.
//!
//! The feature is headless. `app` implements [`ports::BrowserBridge`] and
//! pushes messages into [`service::BrowserService`].

pub mod commands;
pub mod events;
pub mod history;
pub mod model;
pub mod ports;
pub mod service;
pub mod url;
