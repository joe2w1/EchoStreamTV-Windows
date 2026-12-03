pub mod sqlite;

use crate::error::{AppError, AppResult};
use std::path::PathBuf;

pub fn app_data_dir() -> AppResult<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .ok_or_else(|| AppError::Io(std::io::Error::new(std::io::ErrorKind::NotFound, "LOCALAPPDATA not set")))?;
    let dir = base.join("EchoStreamTV");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}
