//! 渠道授权（工单 #86；Python `app/domain/authorization.py`、`app/application/security/authorization.py` 与
//! `app/db/{oper,adapters}/authorization.py`）。
//!
//! 通知渠道里的每个发送者按“通知实例编号 + 平台发送者编号”登记成一个成员，由系统管理员批准后才能执行操作。成员的
//! 订阅与下载归在一个不能登录的内部账号名下；用网页账号生成的一次性关联码证明双方身份后，归属并入该网页账号。
//!
//! - [`rules`]：渠道、能力与操作清单；
//! - [`web`]：网页用户的操作权限；
//! - [`ChannelAuthorization`]：登记、审批、关联与权限判断。权限每次都从数据库读取当前的渠道配置、成员与账号，
//!   停用渠道、撤销授权、停用或降权关联账号后立即生效，没有缓存。
//!
//! # 供消息接收（工单 #88）调用
//!
//! | 函数 | 用途 |
//! |---|---|
//! | [`ChannelAuthorization::request`] | 登记“申请使用”，重复申请不改变已有状态 |
//! | [`ChannelAuthorization::bind`] | 用私聊里收到的关联码把发送者关联到网页账号 |
//! | [`ChannelAuthorization::resolve`]、[`ChannelAuthorization::principal`] | 按渠道身份或成员编号取当前主体，可要求某项能力 |
//! | [`ChannelAuthorization::authorize_operation`] | 判断成员能否执行某个操作 |
//! | [`ChannelAuthorization::is_admin`] | 发送者是否本渠道的管理员 |
//! | [`ChannelAuthorization::find`]、[`ChannelAuthorization::delivery`]、[`ChannelAuthorization::memory_owner`] | 查成员、回执的投递目标、会话记忆的归属键 |
//!
//! 网页用户按权限可以执行的业务操作见 [`authorize_web_operation`]，由 MCP 接口（工单 #95）对个人密钥使用。
//!
//! # 与 Python 版的有意差异
//!
//! - **关联码限次**：同一渠道发送者连续 5 次提交无效关联码后锁定 30 秒，再失败逐次翻倍，最长 15 分钟（与登录限流同一
//!   实现，状态在进程内）；Python 不限次数。
//! - **关联码作废**：账号改密码、停用、降权或删除时一并删除未使用的关联码（见 `mp_auth::users`）；Python 等它到期。
//! - 渠道是否启用在登记申请的同一事务里核对，审批与关联都锁住成员行，并发操作依次生效。

pub mod rules;
mod service;
pub mod web;

pub use web::{authorize_web_operation, web_requirements};

pub use service::{
    AuthorizationError, BINDING_SECONDS, BindingCode, ChannelAuthorization, Member, MemberChange,
    Principal, find_channel, parse_channels,
};
