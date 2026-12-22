//! 内置命令的清单与执行（Python `app/command.py`、`app/application/commands.py`）。
//!
//! 执行统一经 `CommandExcute` 事件：聊天与接口都用 [`Commands::publish`] 发布，[`Commands::listen`] 登记的监听器执行。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};

use mp_message::Message;
use mp_message::receive::InFlight;
use mp_message::typing::Typing;
use mp_notify::py;
use mp_runtime::event::{BoxFuture, Event, EventBus, EventHandler, EventType};
use serde_json::{Map, Value, json};

use crate::access::Access;
use crate::context::{ChatChannel, Context};
use crate::gateway::Gateway;
use crate::list::ListInteraction;
use crate::site;
use crate::transfer::TransferInteraction;

/// 命令做什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Run {
    /// 启动定时服务。
    Job(&'static str),
    Sites,
    Subscribes,
    Downloading,
    Redo,
    ClearCache,
    Restart,
    Version,
}

struct Preset {
    name: &'static str,
    run: Run,
    description: &'static str,
    category: Option<&'static str>,
}

const fn preset(
    name: &'static str,
    run: Run,
    description: &'static str,
    category: Option<&'static str>,
) -> Preset {
    Preset {
        name,
        run,
        description,
        category,
    }
}

/// 内置命令，顺序同 Python。
static PRESETS: [Preset; 10] = [
    preset(
        "/cookiecloud",
        Run::Job("cookiecloud"),
        "同步站点",
        Some("站点"),
    ),
    preset("/sites", Run::Sites, "管理站点", Some("站点")),
    preset(
        "/mediaserver_sync",
        Run::Job("mediaserver_sync"),
        "同步媒体服务器",
        Some("管理"),
    ),
    preset("/subscribes", Run::Subscribes, "管理订阅", Some("订阅")),
    preset("/downloading", Run::Downloading, "正在下载", Some("管理")),
    preset(
        "/transfer",
        Run::Job("transfer"),
        "下载文件整理",
        Some("管理"),
    ),
    preset("/redo", Run::Redo, "手动整理", None),
    preset("/clear_cache", Run::ClearCache, "清理缓存", Some("管理")),
    preset("/restart", Run::Restart, "重启系统", Some("管理")),
    preset("/version", Run::Version, "当前版本", Some("管理")),
];

fn find(name: &str) -> Option<&'static Preset> {
    PRESETS.iter().find(|preset| preset.name == name)
}

/// 命令名与其后的参数；连续空白合并为一个空格。
fn split(text: &str) -> (String, String) {
    let mut words = text.split(py::is_py_space).filter(|word| !word.is_empty());
    let name = words.next().unwrap_or_default().to_owned();
    (name, words.collect::<Vec<_>>().join(" "))
}

/// 注册到渠道菜单的命令。
#[must_use]
pub fn menu() -> Map<String, Value> {
    PRESETS
        .iter()
        .map(|preset| {
            let data = json!({
                "type": "preset",
                "description": preset.description,
                "category": preset.category,
            });
            (preset.name.to_owned(), data)
        })
        .collect()
}

/// 命令清单（`build_command_items`），按分类与名称排列。
#[must_use]
pub fn items() -> Vec<Value> {
    let mut presets: Vec<&Preset> = PRESETS.iter().collect();
    let category = |preset: &Preset| preset.category.unwrap_or("其他");
    presets.sort_by_key(|preset| (category(preset), preset.name));
    presets
        .into_iter()
        .map(|preset| {
            let kind = match preset.run {
                Run::Job(_) => "scheduler",
                _ => "",
            };
            json!({
                "command": preset.name,
                "description": preset.description,
                "category": category(preset),
                "type": kind,
                "pid": null,
            })
        })
        .collect()
}

/// 正在下载的一个任务。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct DownloadingTask {
    /// 名称。
    pub title: Option<String>,
    /// 字节数。
    pub size: Value,
    /// 进度百分比。
    pub progress: f64,
}

/// 重启完成后要通知的人。
#[derive(Debug, Clone, PartialEq)]
pub struct RestartNotice {
    /// 渠道取值。
    pub channel: String,
    /// 来源配置名称。
    pub source: Option<String>,
    /// 用户标识，保留原来的类型。
    pub userid: Value,
}

impl RestartNotice {
    /// 重启完成的消息（`SystemChain.restart_finish`）；`versions` 是后端与前端版本。
    #[must_use]
    pub fn finished(self, versions: &(String, String)) -> Message {
        let context = Context {
            channel: ChatChannel::from_value(&self.channel),
            source: self.source,
            userid: self.userid,
            username: None,
            message_id: Value::Null,
            chat_id: None,
        };
        context.reply(format!("系统已重启完成！\n{}", version_text(versions)))
    }
}

/// `/version` 的内容。
fn version_text((server, front): &(String, String)) -> String {
    format!("当前后端版本：{server}\n当前前端版本：{front}")
}

/// 命令用到的系统能力。
pub trait CommandActions: Send + Sync {
    /// 清理可以重新获取的缓存。
    fn clear_cache(&self) -> BoxFuture<'_, Result<(), String>>;
    /// 当前部署能否重启；不能时返回给用户看的原因。
    fn can_restart(&self) -> Result<(), String>;
    /// 记下完成后要通知的人并请求重启，立即返回；没有受理时返回原因，也不留下记录。
    fn restart(&self, notice: Option<RestartNotice>) -> BoxFuture<'_, Result<(), String>>;
    /// 启动定时服务，执行结束后返回；没有登记或正在运行时直接返回（同 Python）。
    fn run_job(&self, id: &'static str) -> BoxFuture<'_, ()>;
    /// 正在下载的任务。
    fn downloading(&self) -> BoxFuture<'_, Result<Vec<DownloadingTask>, String>>;
    /// 正在下载页面的地址；没有配置外部地址时为 `None`。
    fn downloading_url(&self) -> Option<String>;
    /// 后端与前端版本。
    fn versions(&self) -> (String, String);
}

/// 已发布、等待执行的命令：原文与输入状态不放进事件。
struct Pending {
    text: String,
    typing: Option<Typing>,
}

/// 命令服务的组成部分。
pub struct CommandParts {
    /// 消息出口。
    pub gateway: Arc<dyn Gateway>,
    /// 渠道授权。
    pub access: Arc<dyn Access>,
    /// 系统能力。
    pub actions: Arc<dyn CommandActions>,
    /// `/sites`。
    pub sites: ListInteraction,
    /// `/subscribes`。
    pub subscribes: ListInteraction,
    /// `/redo`。
    pub transfer: TransferInteraction,
    /// 事件总线。
    pub bus: EventBus,
    /// 在途任务。
    pub in_flight: InFlight,
}

/// 命令服务。
pub struct Commands {
    parts: CommandParts,
    pending: Mutex<HashMap<String, Pending>>,
}

impl std::fmt::Debug for Commands {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Commands").finish_non_exhaustive()
    }
}

impl Commands {
    /// 创建；另需 [`Self::listen`] 才会执行命令。
    #[must_use]
    pub fn new(parts: CommandParts) -> Arc<Self> {
        Arc::new(Self {
            parts,
            pending: Mutex::default(),
        })
    }

    /// `/sites` 的会话。
    #[must_use]
    pub fn sites(&self) -> &ListInteraction {
        &self.parts.sites
    }

    /// `/subscribes` 的会话。
    #[must_use]
    pub fn subscribes(&self) -> &ListInteraction {
        &self.parts.subscribes
    }

    /// 整理交互。
    #[must_use]
    pub fn transfer(&self) -> &TransferInteraction {
        &self.parts.transfer
    }

    /// 发布一条命令。事件里的命令文本去掉站点账号密码，原文只在进程内交给监听器。
    pub fn publish(&self, context: &Context, text: &str, typing: Option<Typing>) {
        let request = mp_runtime::event::uuid4();
        let pending = Pending {
            text: text.to_owned(),
            typing,
        };
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(request.clone(), pending);
        let data = json!({
            "cmd": site::redacted(text, false).unwrap_or_else(|| text.to_owned()),
            "user": context.userid,
            "channel": context.channel.map(ChatChannel::value),
            "source": context.source,
            "processing_status": null,
            "request_id": request,
        });
        self.parts
            .bus
            .post(EventType::CommandExcute, Some(data), None);
    }

    /// 校验并发布接口提交的命令（`dispatch_command`）。
    ///
    /// # Errors
    ///
    /// 命令为空或没有注册。
    pub fn dispatch(&self, context: &Context, command: &str) -> Result<Value, String> {
        let command = py::strip(command);
        if command.is_empty() {
            return Err("命令不能为空".into());
        }
        let command = if command.starts_with('/') {
            command.to_owned()
        } else {
            format!("/{command}")
        };
        let (name, _) = split(&command);
        let Some(preset) = find(&name) else {
            let available: Vec<String> = PRESETS
                .iter()
                .map(|preset| format!("{} - {}", preset.name, preset.description))
                .collect();
            return Err(format!(
                "命令 {name} 不存在；可用命令: {}",
                available.join("; ")
            ));
        };
        self.publish(context, &command, None);
        Ok(json!({
            "message": format!("命令 {name} 已触发执行"),
            "command": command,
            "command_desc": preset.description,
        }))
    }

    /// 登记事件监听。
    pub fn listen(self: &Arc<Self>) {
        let commands = Arc::downgrade(self);
        let handler = EventHandler::asynchronous("Command.command_event", move |event| {
            let commands = commands.upgrade();
            Box::pin(async move {
                if let Some(commands) = commands {
                    commands.receive(event);
                }
                Ok(())
            })
        });
        self.parts
            .bus
            .add_listener(EventType::CommandExcute, handler, None);
    }

    /// 收到命令事件：执行放到在途任务里，不占用事件总线。
    fn receive(self: &Arc<Self>, event: &Event) {
        let data = &event.event_data;
        let text = |key: &str| data.get(key).and_then(Value::as_str);
        let pending = text("request_id").and_then(|request| {
            self.pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .remove(request)
        });
        let (command, typing) = match pending {
            Some(pending) => (pending.text, pending.typing),
            None => (text("cmd").unwrap_or_default().to_owned(), None),
        };
        let context = Context {
            channel: text("channel").and_then(ChatChannel::from_value),
            source: text("source").map(str::to_owned),
            userid: data.get("user").cloned().unwrap_or(Value::Null),
            username: None,
            message_id: Value::Null,
            chat_id: None,
        };
        let commands = Arc::clone(self);
        let accepted = self.parts.in_flight.spawn(async move {
            let _typing = typing;
            commands.execute(&context, &command).await;
        });
        if !accepted {
            tracing::warn!("服务正在停止或处理中的消息过多，命令没有执行");
        }
    }

    /// 执行一条命令；没有注册的命令不处理。
    async fn execute(&self, context: &Context, text: &str) {
        let (name, args) = split(text);
        let Some(preset) = find(&name) else {
            return;
        };
        let known = py::truthy(&context.userid);
        // 事件排队期间授权可能已经变化，执行前再确认一次。
        if known && context.channel.is_some_and(ChatChannel::managed) {
            let admin = self.parts.access.is_admin(context).await;
            if !matches!(admin, Ok(true)) {
                let title = "此命令需要管理员授权。";
                self.parts.gateway.post(context.reply(title)).await;
                return;
            }
        }
        let who = if known {
            format!("用户 {} ", context.user_text())
        } else {
            String::new()
        };
        tracing::info!("{who}开始执行：{} ...", preset.description);
        match self.run(context, preset, &args, known).await {
            Ok(()) => tracing::info!("{who}{} 执行完成", preset.description),
            Err(error) => {
                tracing::error!("执行命令 {name} 出错：{error}");
                let title = format!("执行命令 {name} 出错");
                self.parts.gateway.alert(&title, &error);
                if known {
                    let title = crate::FAILED;
                    self.parts.gateway.post(context.reply(title)).await;
                }
            }
        }
    }

    async fn run(
        &self,
        context: &Context,
        preset: &Preset,
        args: &str,
        known: bool,
    ) -> Result<(), String> {
        let gateway = &self.parts.gateway;
        match preset.run {
            Run::Job(id) => {
                if known {
                    let title = format!("开始执行 {} ...", preset.description);
                    gateway.post(context.message(title)).await;
                }
                self.parts.actions.run_job(id).await;
                if known {
                    let title = format!("{} 执行完成", preset.description);
                    gateway.post(context.message(title)).await;
                }
            }
            Run::Sites => self.sites().open(context, args).await?,
            Run::Subscribes => self.subscribes().open(context, args).await?,
            Run::Downloading => self.downloading(context).await?,
            Run::Redo => self.transfer().redo(context, args).await,
            Run::Version => {
                let title = version_text(&self.parts.actions.versions());
                gateway.post(context.reply(title)).await;
            }
            Run::ClearCache => {
                self.parts.actions.clear_cache().await?;
                gateway.post(context.reply("缓存清理完成！")).await;
            }
            Run::Restart => {
                if let Err(reason) = self.restart(context, known).await {
                    tracing::warn!("没有重启：{reason}");
                    if known {
                        gateway.post(context.reply(reason)).await;
                    }
                }
            }
        }
        Ok(())
    }

    /// `SystemChain.restart`：先把回复发出去，再请求重启；不能重启时返回原因。
    async fn restart(&self, context: &Context, known: bool) -> Result<(), String> {
        let (gateway, actions) = (&self.parts.gateway, &self.parts.actions);
        actions.can_restart()?;
        let channel = context.channel.filter(|_| known);
        let notice = channel.map(|channel| RestartNotice {
            channel: channel.value().to_owned(),
            source: context.source.clone(),
            userid: context.userid.clone(),
        });
        if notice.is_some() {
            let title = "系统正在重启，请耐心等候！";
            gateway.post(context.reply(title)).await;
            gateway.flush().await;
        }
        actions.restart(notice).await
    }

    /// `remote_downloading`。
    async fn downloading(&self, context: &Context) -> Result<(), String> {
        let tasks = self.parts.actions.downloading().await?;
        let (title, text) = if tasks.is_empty() {
            ("没有正在下载的任务！".to_owned(), None)
        } else {
            let lines: Vec<String> = tasks
                .iter()
                .enumerate()
                .map(|(index, task)| {
                    let size = if py::truthy(&task.size) {
                        py::format_compact_size(&task.size)
                    } else {
                        py::format_compact_size(&json!(0))
                    };
                    let title = task.title.as_deref().unwrap_or("None");
                    // `round(progress or 0, 1)`：没有进度时是整数 0。
                    let progress = if task.progress == 0.0 {
                        json!(0)
                    } else {
                        json!(py::py_round(task.progress, 1))
                    };
                    let progress = py::py_str(&progress);
                    format!("{}. {title} {size} {progress}%", index + 1)
                })
                .collect();
            (
                format!("共 {} 个任务正在下载：", tasks.len()),
                Some(lines.join("\n")),
            )
        };
        let message = Message {
            mtype: Some("资源下载".into()),
            text,
            link: self.parts.actions.downloading_url(),
            ..context.reply(title)
        };
        self.parts.gateway.post(message).await;
        Ok(())
    }
}
