//! Emby 媒体服务器（`app/modules/emby`）。

pub mod client;
pub mod convert;
pub mod edit;
pub mod module;
mod webhook;

pub use client::{ClientDeps, Emby, InitError, ItemsCursor};
pub use edit::{EditError, MAX_JSON_BYTES, RawItems};
pub use module::{
    AuthCredentials, AuthInterceptCredentials, AuthInterceptHook, ConfigReader, EmbyModule,
    ExistsQuery, MediaServerQueryError, ModuleDeps, SuperuserReader,
};
