//! Tauri-independent Lios application services shared by Desktop and CLI.

use std::path::{Component, Path, PathBuf};

pub mod app_log;
pub mod catalog_probe;
pub mod catalog_sync;
pub mod command_error;
pub mod location;
pub mod production_config;
pub mod recovery_key_service;
pub mod service;
pub mod space_registry;
pub mod task_runner;
pub mod task_support;
pub mod transfer_planner;
pub mod transfer_request;
pub mod worker_supervisor;

pub use command_error::{CommandError, CommandErrorCode};

pub type CommandResult<T> = std::result::Result<T, CommandError>;

pub fn to_err<E>(error: E) -> CommandError
where
    CommandError: From<E>,
{
    error.into()
}

pub fn remote_to_staging_path(staging: &Path, remote_path: &str) -> CommandResult<PathBuf> {
    let relative = Path::new(remote_path);
    if relative.is_absolute()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err(CommandError::invalid_input(format!(
            "invalid remote object path in catalog: {remote_path}"
        )));
    }
    Ok(staging.join(relative))
}

pub fn sha256_hex_file(path: &Path) -> CommandResult<String> {
    lios_core::hash::sha256_file(path).map_err(to_err)
}

pub use service::{CatalogMutationGate, ConfigMutationGate};
pub use transfer_request::{prepare_download_task, PreparedDownload};
