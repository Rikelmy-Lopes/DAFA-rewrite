//! Events published by the settings feature.

use std::any::Any;

use crate::dispatch::Event;
use crate::features::settings::model::SettingsSnapshot;

/// A setting changed and was persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingsChanged {
    /// New configuration snapshot.
    pub snapshot: SettingsSnapshot,
}

impl Event for SettingsChanged {
    fn name(&self) -> &'static str {
        "SettingsChanged"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}

/// A recoverable configuration problem was found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigWarning {
    /// Catalog key that describes the warning.
    pub key: String,
}

impl Event for ConfigWarning {
    fn name(&self) -> &'static str {
        "ConfigWarning"
    }

    fn as_any(&self) -> &dyn Any {
        self
    }
}
