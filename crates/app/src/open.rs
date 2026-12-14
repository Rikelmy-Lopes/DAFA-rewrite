//! Opening completed downloads in the platform file manager.

use std::path::Path;
use std::process::Command;

use thiserror::Error;

/// Failure while asking the platform to open a path.
#[derive(Debug, Error)]
pub enum OpenError {
    /// The platform launcher could not be started.
    #[error("could not open path: {0}")]
    Spawn(String),
}

/// Opens a file with its default application.
///
/// # Errors
///
/// Returns [`OpenError::Spawn`] when the launcher cannot be started.
pub fn open_path(path: &Path) -> Result<(), OpenError> {
    #[cfg(windows)]
    {
        Command::new("cmd")
            .args(["/C", "start", ""])
            .arg(path)
            .spawn()
            .map_err(|error| OpenError::Spawn(error.to_string()))?;
    }
    #[cfg(not(windows))]
    {
        Command::new("xdg-open")
            .arg(path)
            .spawn()
            .map_err(|error| OpenError::Spawn(error.to_string()))?;
    }
    Ok(())
}

/// Reveals a file in the platform file manager.
///
/// # Errors
///
/// Returns [`OpenError::Spawn`] when the launcher cannot be started.
pub fn open_folder(path: &Path) -> Result<(), OpenError> {
    let folder = path.parent().unwrap_or(path);
    #[cfg(windows)]
    {
        Command::new("explorer")
            .arg(folder)
            .spawn()
            .map_err(|error| OpenError::Spawn(error.to_string()))?;
    }
    #[cfg(not(windows))]
    {
        Command::new("xdg-open")
            .arg(folder)
            .spawn()
            .map_err(|error| OpenError::Spawn(error.to_string()))?;
    }
    Ok(())
}
