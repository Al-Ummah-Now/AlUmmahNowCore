//! Typed client for api-videos, generated from its OpenAPI document (`spec/openapi/api-videos.json`
//! via `tools/codegen/openapi_to_rust.py`), plus the hand-written runtime: retries with backoff,
//! the auth refresh hook ([`AuthProvider`]) and the persistent offline write queue ([`queue`]).

pub mod client;
pub mod duplicates;
pub mod events;
pub mod generated;
pub mod notifications;
pub mod playlist_suggest;
pub mod playlists;
pub mod queue;
mod rows;
mod tls;
mod visibility;

pub use aun_common::{Error, Result};
pub use client::{ApiClient, ApiConfig, AuthMode, AuthProvider, Body, RawResponse, RequestSpec, RetryPolicy};
pub use generated::*;
pub use tls::{http_client, http_client_no_redirects};
pub use visibility::Visibility;
