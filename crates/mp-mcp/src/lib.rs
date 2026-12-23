//! 外部智能体使用的 MCP 服务（工单 #95，对应 Python `app/agent/` 与 `app/api/endpoints/mcp.py`）。
//!
//! | 模块 | 内容 |
//! | --- | --- |
//! | [`Server`] | JSON-RPC 分派、工具目录与一次调用的完整流程 |
//! | [`catalog`]、[`schema`]、[`projection`] | 操作目录、参数合同与精简形式 |
//! | [`principal`]、[`confirm`]、[`gateway`]、[`arguments`] | 主体与密钥约束、确认令牌、业务网关、参数校验 |
//! | [`sanitize`]、[`result`] | 脱敏、封装与截断 |
//! | [`service`]、[`database`]、[`knowledge`]、[`resources`] | 下载器与媒体服务器动作、数据库、中心资料、只读文档 |
//! | [`host`] | 宿主能力的端口，由 `mp-api` 实现 |
//!
//! 协议、错误码、文案、分页与截断与 Python 一致，由 `contracts/mcp/` 逐条对拍。操作目录和参数合同在编译时读入，
//! 不在运行时重新推导；没有对应接口的操作见 [`catalog::REMOVED`]，等插件子系统（#98、#103）的见
//! [`catalog::HIDDEN_UNTIL_PLUGINS`]。插件自带的工具由 #103 接入，目前没有。
//!
//! # 与 Python 有意不同
//!
//! 安全：
//!
//! - 受限的管理员密钥能正常使用：Python 给它签发身份对不上的令牌，业务调用一律 401。这里用真实身份，由宿主在鉴权
//!   之后只减不增地收窄。
//! - 确认令牌在过期前一直记得已用过，见 [`confirm`]。
//! - 数据库工具的只读与凭据保护由数据库会话保证：查询在只读事务里执行并回滚，按实际加锁的表判断是否碰到凭据表；
//!   凭据表有 15 张（`database/sql.rs`），Python 只有 `systemconfig`；`COPY` 一律不允许。
//!   Python 只看语句文本，视图、函数与转义标识符都能绕过。读写服务器文件、连接别的库和管理服务器的函数一律拒绝；数据库
//!   错误只回类别，因为原文可能含凭据。
//! - `show_secrets` 写成 `"true"`、`1` 或放进编码后的请求体，以及带 `write` 的数据库查询，同样要确认。
//! - 深层内容先去掉凭据再转成文本；数据库工具的语句、结果与错误不进日志；审计日志不写调用方给出的未知名称。
//! - 从服务器文件添加种子时只接受 16 MiB 以内、内容是种子的普通文件，也不展开 `~`；SQL 文件上限 1 MiB。
//! - 资源编译在程序里，不读服务器目录。
//!
//! 其他：
//!
//! - 等待超时后请求继续执行到底，不中途取消。
//! - 解析错误与参数类型错误的英文细节用自己的写法，错误类别相同。
//! - 查询不存在的表回「table not found」，Python 会返回整段调用栈；NaN、区间等少见类型以文本返回。
//! - 没有内置智能体，也就没有交互优先级；开关与目录每次实时读取。

pub mod arguments;
pub mod catalog;
pub mod confirm;
pub mod database;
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
pub mod service;

pub use server::{PROTOCOL_VERSIONS, Reply, SCHEMA_MODE_HEADER, Server, Tool};
