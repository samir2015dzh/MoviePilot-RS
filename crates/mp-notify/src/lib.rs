//! 消息通知渠道：企业微信、Telegram、微信 ClawBot（工单 #39，P3 外部客户端）。
//!
//! 移植 Python `app/modules/wechat/`、`app/modules/telegram/`、`app/modules/wechatclawbot/`
//! 的客户端、回调解析与加解密，以 `contracts/notify/` 的 HTTP 回放契约逐请求、逐字节对拍。
//! 不含业务端点；后台轮询与长连接见“延后事项”。
//!
//! # 模块与 Python 对应
//!
//! | Rust | Python |
//! |---|---|
//! | [`wechat::app::WeChat`] | `app/modules/wechat/wechat.py` `WeChat`：`access_token` 缓存与过期刷新、`errcode` 重试、文本/图文/原生图片/文件发送、素材下载、菜单 |
//! | [`wechat::crypto`] | `app/modules/wechat/WXBizMsgCrypt3.py`：SHA-1 签名、PKCS#7、AES-256-CBC 加解密、URL 验证、被动回复包；随机前缀可注入 |
//! | [`wechat::parse`] | `WechatModule.message_parser`：应用模式加密 XML 回调与智能机器人 JSON 回调 |
//! | [`telegram::api::BotApi`] | `app/modules/telegram/botapi.py`：Bot API 调用、错误分类（API/网络/限流）、文件上传 |
//! | [`telegram::client::Telegram`] | `app/modules/telegram/telegram.py` `Telegram`：格式化、按钮、长消息分块、海报降级、429 冷却与补发、话题与用户会话映射、编辑/删除、命令、更新与按钮回调处理 |
//! | [`telegram::format`] | `telegram.py` 的格式化辅助与 `_HtmlMessageSplitter` |
//! | [`telegram::parse`] | `TelegramModule.message_parser` |
//! | [`clawbot::ilink::ILinkClient`] | `wechatclawbot.py` `ILinkClient`：报文候选回退、`getuploadurl` + CDN（AES-128-ECB）媒体上传、二维码、轮询解析、连接探测 |
//! | [`clawbot::bot::WechatClawBot`] | `wechatclawbot.py` `WechatClawBot`：登录状态存储、目标选择、发送、附件下载解密、缓存迁移 |
//! | [`clawbot::parse`] | `WechatClawBotModule.message_parser`（含 7 天消息去重） |
//! | [`admin`] | `app.application.messaging.channel.admin` 与 `_should_reject_admin_command` |
//! | [`incoming::IncomingMessage`] | `app/schemas/message.py` `IncomingMessage`（字段顺序同 `model_dump()`） |
//! | [`image::load_image`] | `app.adapters.system.attachment.load_image` |
//! | [`config`] | `ServiceConfigHelper.get_notification_configs` 与各渠道 `init_service`（`SystemConfig` `Notifications` 最小接线） |
//! | `runtime::Retry`（crate 内部） | `app.runtime.execution.retry`（3 次尝试，等待 3、6 秒，告警 `"{e}, {n} 秒后重试 ..."`） |
//!
//! 时钟、等待、随机数经 [`runtime::Hooks`] 注入（生产用 [`runtime::SystemHooks`]），测试按导出脚本的
//! 确定序列注入，从而对拍令牌过期、限流冷却、`uuid4`、`os.urandom`、加密随机前缀。
//!
//! # 契约
//!
//! `contracts/notify/<渠道>/`（`wechat`、`telegram`、`wechatclawbot`），由
//! `scripts/export_notify_contract.py` 驱动真实 Python 代码对本地 mock 生成：`client.json` 是 HTTP 回放场景
//! （mock 响应、调用步骤、返回值、实际请求、等待、warning 及以上日志），`parse.json` 是入站解析，
//! `wechat/crypto.json` 是加解密向量。字段与占位符说明见 `contracts/README.md`。`tests/` 下的测试对每个
//! 场景启动本地 mock 回放，只规整本质上不确定的部分：`python-` 开头的库默认 User-Agent 与库默认 `Accept`
//! 不比较、`ConnectionError:` 后的底层错误描述统一为 `<transport>`、multipart 边界替换为 `{boundary}`。
//!
//! # 有意差异
//!
//! - **库默认请求头**：只发送 Python 代码显式给出的请求头；requests/urllib3 自动加的 `User-Agent: python-requests/…`
//!   与 `Accept-Encoding`、`Connection` 不复刻（CDN 上传这类契约记录了 `Accept: */*` 的请求显式补上）。
//! - **超时**：requests 的连接/读取分段超时合并为总超时（Telegram 15 + 30 秒记为 45 秒，长轮询为 `timeout + 15 + 15`）。
//! - **GET 重放**：`mp-http` 对幂等 GET 在协议级断连时重放一次；Python `RequestUtils` 的重试路径不同，契约中的断连场景
//!   结果一致，但线上可能多一次 GET。
//! - **multipart 边界**：随机生成 32 位十六进制，不占用注入的 `urandom` 序列（以免改变 `ClawBot` 文件键）。
//! - **企业微信 XML**：roxmltree 会把相邻文本与 CDATA 合并为一个节点，minidom 的 `firstChild.data` 只取第一段；
//!   正常回调只有单个 CDATA，结果一致。
//! - **企业微信 XML 的 DTD**：带 DTD 的回调一律按解析失败处理，不展开实体；Python 的标准库解析器会展开内部实体。
//! - **Telegram HTML 分块**：实体反转义长度只认数字实体与 20 个常用命名实体，其余命名实体按原文长度计
//!   （Python 用 `html.unescape` 全表）。
//! - **Telegram Markdown**：`telegramify-markdown` 未迁移，转换经 [`telegram::format::MarkdownRenderer`] 注入；
//!   默认 [`telegram::format::EscapeMarkdown`] 只转义 `MarkdownV2` 特殊字符，长 Markdown 按 4096 字符切分；
//!   正式服务用 [`telegram::format::NoticeMarkdown`]，另外支持粗体、链接与已有的转义，其余写法按字面显示。
//!   测试用契约中的 `standardize` 对照表。
//! - **Rich Message**：`send_msg(rich_message=…)` 直接按纯文本降级路径发送（Python 先尝试 Rich Message 再降级）；
//!   通知的结构化正文由 `mp-message` 改用普通消息排版。
//! - **海报下载**：[`image::ImageFetcher`] 由宿主注入，生产用 [`image::ProxyImageFetcher`]（经 `mp-image` 检查地址并缓存）。
//! - **远程图片**：注入 [`runtime::NotifyEnv::images`] 后，原图与 `ClawBot` 附图都经它下载，由它检查地址；没有注入时与 Python 一样直接连接。
//! - **话题 ID**：`TELEGRAM_TOPIC_ID` 只接受 ASCII 数字（Python `str.isdigit()` 也接受其他 Unicode 数字）。
//! - **`ClawBot` MIME**：只用 Python `mimetypes` 内置表（198 项），不读系统 `/etc/mime.types`。
//! - **`ClawBot` 相对图片地址**：未配置 `APP_DOMAIN`（[`runtime::NotifyEnv::app_domain`]）时视为加载失败
//!   （Python 抛 `AttributeError`）；补全地址时不重新编码查询串。
//! - **`ClawBot` 畸形报文**：`voice`/`mixed` 等字段不是字典时按空处理（Python 抛 `AttributeError` 中断本轮轮询）。
//! - **配置校验**：`NotificationConf` 只校验字段类型，错误描述为简化格式（非 pydantic 原文）；
//!   企业微信智能机器人模式（`WECHAT_MODE=bot`）的实例记为初始化失败，不参与发送。
//! - **随机源**：生产随机数取自操作系统（`getrandom`）；企业微信随机前缀为 16 位数字但首位可能为 0。
//!
//! # 延后事项
//!
//! - Telegram 与 `ClawBot` 的后台轮询循环在 `mp-message` 的 `receive`（工单 #88），本 crate 只提供单次
//!   [`telegram::api::BotApi::get_updates`] / [`telegram::client::Telegram::handle_update`] 与
//!   [`clawbot::bot::WechatClawBot::poll_once`]。
//! - 企业微信智能机器人（WebSocket 长连接 `WeChatBot`）的发送；其 JSON 回调解析已实现。
//! - `telegramify-markdown` 的完整移植、Rich Message。
//! - 语音转码（ffmpeg）。豆瓣图片签名与 `APP_DOMAIN` 图片代理由宿主经 [`runtime::NotifyEnv::image_url_mapper`] 注入
//!   `mp_image::notification::build_wechat_image_url`。
//! - 统一授权见 `mp-authorization`，消息处理链见 `mp-interaction`。
//!
//! 通知场景开关、模板、发送时段、渠道管理与 `ClawBot` 登录状态的文件持久化见 `mp-message`（工单 #87）。

pub mod admin;
pub mod cards;
pub mod clawbot;
pub mod config;
pub mod fsio;
pub mod http;
pub mod image;
pub mod incoming;
pub mod py;
pub mod runtime;
pub mod telegram;
pub mod wechat;
