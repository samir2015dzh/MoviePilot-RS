//! qBittorrent 下载器：WebUI API 客户端（对应 `qbittorrent-api`）、MoviePilot 封装
//! （`app/modules/qbittorrent/qbittorrent.py`）与模块（`app/modules/qbittorrent/__init__.py`）。

pub mod api;
pub mod client;
pub mod cookie;
pub mod download;
pub mod encode;
pub mod error;
pub mod module;
pub mod version;

pub use api::{AddResponse, ApiOptions, QbApi, TorrentsAddParams, TorrentsInfoQuery};
pub use client::{
    AddTorrent, ClientDeps, InitError, Qbittorrent, TextOrList, TorrentContent,
    parse_add_torrent_response,
};
pub use download::{DownloadContent, PendingCheckRequest, SelectionContext, SubmitRequest};
pub use error::ApiError;
pub use module::{
    ExistingTaskFile, ModuleDeps, QbittorrentModule, RandomString, UpdateTorrent,
    UpdateTorrentResult, default_random_string, normalize_torrent_state,
};
pub use version::{ApiVersion, InvalidVersion};
