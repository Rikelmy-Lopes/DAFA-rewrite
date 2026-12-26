//! Downloads feature: queue, transfers, persistence and bandwidth.
//!
//! The feature exposes commands, queries, events and a constructor that takes
//! its ports. The composition root wires concrete adapters.

pub mod actions;
pub mod bandwidth;
pub mod commands;
pub mod error;
pub mod events;
pub mod filename_resolver;
pub mod http_adapter;
pub mod model;
pub mod ports;
pub mod scheduler;
pub mod segment_store;
pub mod service;
pub mod state_store;
#[cfg(test)]
mod test_storage;
pub mod transfer;
pub mod url;
