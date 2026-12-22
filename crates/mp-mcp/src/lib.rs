//! MCP 服务（工单 #95）。

pub mod arguments;
pub mod catalog;
pub mod confirm;
mod evidence;
pub mod gateway;
pub mod host;
mod input;
pub mod knowledge;
pub mod principal;
pub mod projection;
pub mod py;
pub mod resources;
pub mod result;
pub mod sanitize;
pub mod schema;
mod server;

pub use server::{PROTOCOL_VERSIONS, Reply, SCHEMA_MODE_HEADER, Server, Tool};
