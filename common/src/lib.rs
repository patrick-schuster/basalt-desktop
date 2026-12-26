//! Shared pack selection, downloads, folder browsing, config block edits, model entry contexts, removal and file helpers.
#[cfg(windows)]
mod acl;
pub mod attach;
pub mod browse;
pub mod context;
pub mod docs;
pub mod entry_edit;
pub mod fetch;
pub mod packs;
pub mod realpath;
pub mod remove;
pub mod util;

/// Desktop and Manager must agree before using the paired API. Keep changes within a protocol additive.
pub const MANAGER_PROTOCOL: u32 = 1;

/// What `PUT /m/v1/config` and `POST /m/v1/config/rollback` answer with status 409 when the `revision` they name is no
/// longer the file's: the file changed since the caller read it. The text is the whole `error`, so a caller tells it
/// from any other refusal by comparing.
pub const CONFIG_CHANGED: &str = "The config file changed since it was read.";
