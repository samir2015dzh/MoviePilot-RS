//! Emby 媒体服务器（`app/modules/emby`）。

pub mod client;
pub mod convert;
pub mod module;
mod webhook;

pub use client::{ClientDeps, Emby, InitError, ItemsCursor};
pub use module::{
    AuthCredentials, AuthInterceptCredentials, AuthInterceptHook, ConfigReader, EmbyModule,
    ExistsQuery, MediaServerQueryError, ModuleDeps, SuperuserReader,
};
