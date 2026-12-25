//! 消息通知的发送（工单 #87）。
//!
//! 渠道客户端在 `mp-notify`；这里负责“发什么、发给谁、何时发”，对应 Python：
//!
//! | 模块 | Python |
//! |---|---|
//! | [`service`] | `app/chain/_messaging.py` 的 `NotificationMixin`：渲染、写历史、路由、事件与投递 |
//! | [`route`] | `_notification_route_steps`、`app/application/notification.py` 的开关 |
//! | [`template`]、[`literal`] | `app/application/messaging/message.py` 的 `TemplateHelper`、`MessageTemplateHelper` |
//! | [`schedule`]、[`queue`] | `MessageQueueManager`、系统配置 `NotificationSendTime` |
//! | [`channel`] | `app/modules/__init__.py` 的 `_MessageBase` 与三个渠道模块的 `post_message` |
//! | [`manage`]、[`config`] | `app/api/endpoints/notification.py`、`WechatClawBotModule.channel_manage` |
//! | [`receive`]、[`typing`] | 各渠道模块的 `message_parser`、轮询线程与处理状态（工单 #88） |
//! | [`channel_settings`] | `app/application/messaging/channel/catalog.py`（只导入） |
//! | [`history`] | `app/db/oper/message.py`、`app/db/models/message.py` |
//! | [`system`] | `MessageHelper`（网页实时消息） |
//! | [`clawbot_store`] | `FileCache()` 中的 `ClawBot` 登录状态 |
//!
//! 消息收到之后的授权、命令与交互在 `mp-interaction`。
//!
//! # 与 Python 不同
//!
//! 安全：
//!
//! - **模板沙箱**：字面量只接受常量；Jinja 在没有加载器的环境中渲染，限制指令预算、宏递归、模板与结果长度，见
//!   `mp_naming::jinja::render_sandboxed`。渲染结果只能写入标题、正文、图片、链接、按钮等内容字段；Python 可以设置任意字段，
//!   包括接收人与要上传的本地文件路径。
//! - **不把个人消息发给别人**：消息给出了目标却没有本渠道的标识时不发送（Python 的企业微信改发 `@all`，`ClawBot` 改发默认
//!   目标或全部已知用户）；企业微信应用模式不把 `WECHAT_BOT_CHAT_ID` 当作管理员默认目标（Python 会因此改发 `@all`）；
//!   写了接收用户却没有写渠道、又启用了多种渠道时不发送（Python 用同一标识发往全部渠道）。
//! - **历史可见范围**：普通用户看不到写明发给其他人的记录（Python 只按消息类型放行）。
//! - **凭据**：保存渠道配置的响应把令牌、密钥与 Webhook 地址换成 `***`；原样提交 `***` 时保留已保存的值。
//! - **日志**：发送时不记录消息全文与接收人（Python 记录整条消息）。
//!
//! 可靠性：
//!
//! - **业务不等渠道**：时段内的消息也交给后台任务发送（Python 在调用线程里同步发送）；各渠道同时发送，互不等待。
//! - **停机**：先发完已决定立即发送的消息，最多等 10 秒；时段外排队的消息同 Python 一样丢弃，并在日志里写明数量。
//! - **持久通知重试**：同一事件只重发给尚未确认的渠道（Python 对全部渠道重发）。
//! - **写历史失败**：普通通知照常发送并记录错误（Python 抛给业务方）。
//!
//! 照搬 Python：只有 Telegram 未确认送达时按失败处理，企业微信与 `ClawBot` 的失败只记日志；开关为 `admin,user` 且关联用户
//! 就是管理员时会收到两条；时段外的消息不持久化。
//!
//! 语音文件暂按文字发送，语音编码由智能体相关工单接入。

pub mod channel;
pub mod channel_settings;
pub mod clawbot_store;
pub mod config;
pub mod history;
pub mod literal;
pub mod manage;
pub mod message;
pub mod queue;
pub mod receive;
pub mod route;
pub mod schedule;
pub mod service;
pub mod system;
pub mod template;
pub mod typing;

pub use message::Message;
pub use service::{MessageDeps, MessageService};
pub use template::RenderContext;
