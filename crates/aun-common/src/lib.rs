//! Shared foundations for `aun-core`: the error model and the platform-adapter traits that native
//! apps implement. See `docs/PLAN.md` §4 and §6.

pub mod agent_marker;
pub mod api_error;
pub mod display_name;
mod error;
pub mod lock;
pub mod platform;
pub mod security;
pub mod short_links;
pub mod tenant;
pub mod time;

pub use error::{Error, Result};

/// The core library version (the workspace version).
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
