//! `CookieCloud`（工单 #66；Python `app/adapters/external/cookiecloud.py`、`app/chain/site.py` 的
//! `sync_cookies`、`app/api/servcookie.py` 的数据部分与 `app/foundation/crypto.py` 的 `CryptoJsUtils`）。
//!
//! - [`crypto`]：`CryptoJS` 兼容的 AES 解密与密钥派生，错误文案与 Python 一致。
//! - [`client`]：读取本地密文文件或远端服务，解密并按站点域名归组 Cookie。
//! - [`sync`]：把 Cookie 同步到站点表：连通的站点不动，失效的更新 Cookie，资源包支持的新站点探测后新增。
//! - [`store`]：本地服务保存、读取与解密载荷，以及有上限的 gzip 解压。
//!
//! 与 Python 的差异：解密出的 JSON 嵌套超过 [`crypto::MAX_JSON_DEPTH`] 层时按解密失败处理（Python 受解释器递归
//! 上限约束）；`NaN`、`Infinity` 读成 `null`；孤立代理码元读成 U+FFFD；超出 64 位的整数读成
//! 浮点数。

pub mod client;
pub mod crypto;
pub mod store;
pub mod sync;
mod value;

pub use client::{CookieCloudSettings, Download};
pub use sync::{CookieCloudSync, MessageLevel, SyncHost};
