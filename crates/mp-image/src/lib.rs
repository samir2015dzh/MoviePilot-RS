//! 图片代理（Python `app/application/image.py`、`app/application/security/url.py` 的图片部分与
//! `app/application/messaging/image.py`）。
//!
//! | 模块 | 内容 |
//! |---|---|
//! | [`proxy`] | 地址检查、逐跳抓取、缓存：[`ImageProxy`] |
//! | [`url`] | 地址写法、允许名单、受信主机、媒体服务器缩略图与 GitHub 镜像地址 |
//! | [`address`] | 公网地址判断与允许的非公网网段 |
//! | [`dns`]、[`transport`] | 解析与请求端口，以及生产实现 |
//! | [`mod@format`] | 按内容识别并校验图片 |
//! | [`cache`] | 磁盘缓存 |
//! | [`sign`]、[`notification`] | 图片地址签名、通知图片地址 |
//!
//! # 地址检查
//!
//! 请求的每一跳都先解析域名、检查全部地址，再只连接到检查过的地址，两次解析结果不同也绕不过去。检查在端口之外进行：
//! 端口只收到检查过的地址，生产代码没有放行开关。经代理时域名由代理解析，见下。
//!
//! # 与 Python 版的差异
//!
//! 收紧安全的部分：
//!
//! - **固定连接地址**：Python 检查后由 HTTP 客户端重新解析，DNS 重绑定可以绕过。直连时也不读环境代理。
//! - **公网地址判断**更严：NAT64 地址看内嵌的 IPv4，IPv6 只认全球单播，IPv4 组播与 `168.63.129.16` 不算公网（Python 的
//!   `is_global` 都放行）；这些地址仍可由 `IMAGE_PROXY_ALLOWED_PRIVATE_RANGES` 显式允许。
//! - **地址写法**：拒绝用户信息、控制字符，以及主机部分的空白、反斜杠与百分号。Python 只在重定向目标上拒绝用户信息。
//! - **允许名单里的空项忽略**：Python 会把它当成任意以点结尾的主机。
//! - **大小与时间上限**：正文解压后最多 32 MiB，取一张图最多两分钟；Python 都没有上限。
//! - **内部抓取**（[`ImageProxy::fetch_internal`]）首跳也检查地址；Python 只检查重定向目标。
//! - **日志**只写协议、主机与端口；Python 写完整地址，会带出媒体服务器的 `api_key`。
//! - **缓存文件名**是完整 SHA-256、没有扩展名，不与 Python 共用；不跟随符号链接。Python 截取 16 位并拼上地址里的扩展名。
//!
//! 其他：
//!
//! - 图片只校验结构，不解码；支持的格式见 [`mod@format`]。
//! - 被拒绝的重定向目标也写阻断日志；阻断日志的汇总在窗口过后的下一次拒绝时写出，没有定时任务。
//! - IPv6 内网地址直连；Python 的内网判断只认 IPv4，会把它们交给系统代理。
//!
//! # 已知限制
//!
//! 经 HTTP/SOCKS 代理时，目标域名由代理解析，只能检查本机的解析结果，无法保证代理连接的是同一地址。强行让代理按地址连接
//! 会破坏按域名分流，也会用上可能被污染的本地解析结果，因此保持 Python 的做法。

pub mod address;
mod block_log;
pub mod cache;
pub mod dns;
pub mod format;
pub mod notification;
pub mod proxy;
pub mod sign;
pub mod transport;
pub mod url;

pub use proxy::{Image, ImageConfig, ImageProxy, ImageRequest};
