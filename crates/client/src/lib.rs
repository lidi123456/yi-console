//! Yi Console client core, shared by the Tauri app and the web mode.

pub mod api;
pub mod compat;
pub mod deploy;
pub mod devtools;
pub mod ext;
pub mod forward;
pub mod hosts;
pub mod ipc_bridge;
pub mod localbin;
pub mod localipc;
pub mod pdf_shell;
pub mod preview;
pub mod preview_http;
pub mod rpc;
pub mod session_cache;
pub mod settings;
pub mod ssh;
pub mod sshconfig;

pub use api::{error_code, error_detail, ClientHub, Sink};
pub use ext::{Extension, Identity};
pub use yi_proto::{AppError, ErrorDetail};
