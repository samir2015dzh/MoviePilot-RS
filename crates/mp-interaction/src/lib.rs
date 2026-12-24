//! 聊天里的交互与命令（工单 #88）：渠道成员的申请与准入、媒体搜索/订阅/下载、站点与订阅列表、整理失败处理、内置命令。
//!
//! | 模块 | Python |
//! | --- | --- |
//! | [`chain`] | `app/chain/message.py`、`interaction/router.py` |
//! | [`media`] | `app/chain/interaction.py` |
//! | [`list`]、[`site`]、[`subscribe`] | `app/application/messaging/{site,subscribe}.py` |
//! | [`transfer`] | `app/chain/transfer/{retry,history}.py` 的交互部分 |
//! | [`commands`] | `app/command.py`、`app/application/commands.py` |
//! | [`title`] | `app/domain/title.py`、`is_link` |
//!
//! 搜索、下载、订阅、站点与整理由各模块的 `*Actions` 端口接到现有实现；消息的收发与历史由 `mp-message` 负责，成员授权由
//! `mp-authorization` 负责。
//!
//! # 与 Python 的有意差异
//!
//! 安全：
//!
//! - **会话归属**：交互会话属于“渠道 + 来源 + 用户”。Python 只按用户标识查找，不同渠道里标识相同的两个人会共用会话，
//!   也能操作对方的按钮。
//! - **关联码**：只在私聊里接受，群里发来时提示重新生成；引号包住、没有空格、只发关联码本身等写法也不会当作普通消息记录或
//!   搜索。Python 群聊也接受，写法稍有不同就会写入消息历史并广播给插件。
//! - **站点账号**：`cookie <id> <用户名> <密码>` 已经不能更新 Cookie（#118），照旧写法发来时只说明改用什么；内容仍不写入消息
//!   历史、日志与 `CommandExcute` 事件，也不当作片名搜索。Python 会去登录，并原样写入历史与事件。
//! - **命令执行前再确认一次管理员**：事件排队期间授权可能已被撤销。
//! - **网页普通用户**按自己的网页权限使用搜索、订阅、下载；Python 不检查。
//! - 数据库与内部错误只写日志，用户看到“操作失败，请稍后重试”；Python 没有任何回应。
//!
//! 行为：
//!
//! - 同一媒体会话的操作依次处理，连续点两次按钮不会同时修改会话。
//! - `/version` 与重启完成的通知只报告本地版本：Python 另查 GitHub 上 Python 版的最新发行版本，与 Rust 版的版本号无关。
//! - `/restart` 先确认部署支持重启，不能重启时说明原因，也不留下重启记录；Python 总是先回复“正在重启”，失败没有提示，记录会让
//!   以后任意一次启动误报“重启完成”。内置插件编译在程序里，重启前没有插件目录要备份。
//! - 插件按钮回复“暂不支持”：内置插件都不发按钮（见 `mp-plugin`）。插件命令与内置命令重名时内置的生效，Python 相反。
//! - 处理状态（正在输入）在进程内传递，`CommandExcute` 事件的 `processing_status` 恒为空，另带 `request_id`。
//! - 没有已注册的插件时，未识别的文本只发布 `UserMessage` 事件，没有回应（同 Python 未安装插件时）。
//!
//! 照搬的 Python 问题：
//!
//! - `AUTO_DOWNLOAD_USER` 名单按文本比较，Telegram 的整数标识永远匹配不上，只有 `all` 有效。
//! - 管理员用关联码关联账号后，申请时建的内部账号仍启用并带同一绑定标识，按绑定查用户总是命中两位而放弃，新增的订阅记在
//!   渠道里的名字下；下载从不查绑定。普通成员不受影响，按授权记录里的归属账号登记。
//! - 整数形式的编号没有上限，超出范围的编号按“不存在”处理。

pub mod access;
pub mod cards;
pub mod chain;
pub mod commands;
pub mod context;
pub mod gateway;
pub mod list;
pub mod media;
pub mod site;
pub mod store;
pub mod subscribe;
pub mod title;
pub mod transfer;
mod view;

/// 内部错误时给用户的提示。
pub(crate) const FAILED: &str = "操作失败，请稍后重试";
