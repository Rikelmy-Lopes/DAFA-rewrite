//! Headless core for the DAFA download manager.
//!
//! The crate owns feature logic, commands, events, use cases, ports and
//! adapters. It contains no GUI types and no windowing dependencies. Feature
//! code is organized by feature under [`features`]; shared infrastructure lives
//! in [`clock`], [`ids`], [`i18n`], [`dispatch`], [`ports`] and [`paths`].

#![deny(missing_docs)]

pub mod clock;
pub mod dispatch;
pub mod file_extensions;
mod http_url;
pub mod i18n;
pub mod ids;
pub mod logging;
mod manifest_format;
pub mod paths;
pub mod ports;

pub mod features;
