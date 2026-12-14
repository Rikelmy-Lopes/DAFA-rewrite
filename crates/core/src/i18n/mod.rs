//! Internationalization: embedded catalog and locale-aware formatting.

pub mod catalog;

pub use catalog::{format_datetime, Catalog, I18nError};
