//! UniFFI facade for `aun-core`. This is the only crate that crosses the FFI boundary
//! (docs/PLAN.md §3): it wraps the plain-Rust core crates in FFI-friendly objects and records.
//!
//! Generated bindings: Swift module `AunCore`, Kotlin package `net.alummahnow.core`,
//! C# namespace `AlUmmahNow.Core`.

// The constructors from before tenants existed stay exported until every app has moved.
#![allow(deprecated)]

uniffi::setup_scaffolding!("aun_core");

mod agent_local;
mod api;
mod auth;
mod diagnostics;
mod downloads;
mod duplicates;
mod error;
mod media;
mod names;
mod notifications;
mod platform;
mod player;
mod playlist_suggest;
mod playlists;
mod runtime;
mod search;
mod short_links;
mod sync;
mod telemetry;
mod tenant;
mod updates;
mod upload;
mod visibility;

pub use agent_local::*;
pub use api::*;
pub use auth::*;
pub use diagnostics::*;
pub use downloads::*;
pub use duplicates::*;
pub use error::AunError;
pub use media::*;
pub use names::*;
pub use notifications::*;
pub use platform::*;
pub use player::*;
pub use playlist_suggest::*;
pub use playlists::*;
pub use search::*;
pub use short_links::*;
pub use sync::*;
pub use telemetry::*;
pub use tenant::*;
pub use updates::*;
pub use upload::*;
pub use visibility::*;

/// The `aun-core` version, e.g. `"0.1.0"`. Apps log it and send it with telemetry.
#[uniffi::export]
pub fn core_version() -> String {
    aun_common::VERSION.to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn version_matches_workspace() {
        assert_eq!(super::core_version(), env!("CARGO_PKG_VERSION"));
    }
}
