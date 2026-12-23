//! 插件可以使用的宿主能力。

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use indexmap::IndexMap;
use jiff::tz::TimeZone;
use mp_message::Message;
use mp_runtime::event::{BoxFuture, EventBus, EventType};
use serde_json::{Map, Value};
use sqlx::PgConnection;
use tokio::sync::watch;
use tracing::error;

use crate::manifest::Manifest;
use crate::plugin::PluginResult;
use crate::scope::TaskScope;
use crate::store::PluginStore;

/// 框架需要宿主提供的能力。
pub trait Host: Send + Sync {
    /// 当前的站点认证等级。
    fn auth_level(&self) -> i64;
    /// 定时计划使用的时区。
    fn timezone(&self) -> TimeZone;
    /// 发送通知。
    fn notify(&self, message: Message) -> BoxFuture<'_, ()>;
    /// 网页端的系统消息（Python `systemmessage.put`）。
    fn alert(&self, title: &str, text: &str);
    /// 网页上某个插件页面的完整地址；没有配置访问域名时为 `None`。
    fn plugin_link(&self, instance_id: &str) -> Option<String>;
}

pub(crate) struct ContextParts {
    pub(crate) manifest: &'static Manifest,
    pub(crate) instance_id: String,
    pub(crate) store: PluginStore,
    pub(crate) bus: EventBus,
    pub(crate) host: Arc<dyn Host>,
    pub(crate) scope: Arc<TaskScope>,
    /// 本次构造的对象被替换后，还没开始的延迟任务不再执行。
    pub(crate) retired: watch::Receiver<bool>,
}

/// 一个插件实例的上下文，克隆后共享同一实例。
#[derive(Clone)]
pub struct PluginContext {
    parts: Arc<ContextParts>,
}

impl fmt::Debug for PluginContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "PluginContext({})", self.parts.instance_id)
    }
}

impl PluginContext {
    pub(crate) fn new(parts: ContextParts) -> Self {
        Self {
            parts: Arc::new(parts),
        }
    }

    /// 实例标识；没有分身时就是插件标识。
    #[must_use]
    pub fn id(&self) -> &str {
        &self.parts.instance_id
    }

    /// 定时计划使用的时区。
    #[must_use]
    pub fn timezone(&self) -> TimeZone {
        self.parts.host.timezone()
    }

    /// 已保存的业务配置。
    pub async fn config(&self) -> PluginResult<Map<String, Value>> {
        Ok(self.parts.store.config(self.id()).await?)
    }

    /// 改写业务配置，例如关掉“立即运行一次”。只写库，不会重新构造插件。
    pub async fn save_config(&self, config: &Map<String, Value>) -> PluginResult<()> {
        let source = self.parts.manifest.id;
        self.parts
            .store
            .save_config(self.id(), source, config)
            .await?;
        Ok(())
    }

    /// 另一个插件的业务配置（Python `get_config(plugin_id)`），没有时为空对象。
    pub async fn config_of(&self, id: &str) -> PluginResult<Map<String, Value>> {
        Ok(self.parts.store.config(id).await?)
    }

    /// 读取一项插件数据。
    pub async fn data(&self, key: &str) -> PluginResult<Option<Value>> {
        Ok(self.parts.store.data(self.id(), key).await?)
    }

    /// 全部插件数据，按写入次序。
    pub async fn all_data(&self) -> PluginResult<IndexMap<String, Value>> {
        Ok(self.parts.store.all_data(self.id()).await?)
    }

    /// 保存一项插件数据。
    pub async fn save_data(&self, key: &str, value: &Value) -> PluginResult<()> {
        Ok(self.parts.store.save_data(self.id(), key, value).await?)
    }

    /// 在调用方的事务里读取一项插件数据；数据要与别的表一起改时用。
    pub async fn data_in(&self, db: &mut PgConnection, key: &str) -> PluginResult<Option<Value>> {
        Ok(PluginStore::data_in(db, self.id(), key).await?)
    }

    /// 在调用方的事务里保存一项插件数据。
    pub async fn save_data_in(
        &self,
        db: &mut PgConnection,
        key: &str,
        value: &Value,
    ) -> PluginResult<()> {
        Ok(PluginStore::save_data_in(db, self.id(), key, value).await?)
    }

    /// 删除一项插件数据。
    pub async fn delete_data(&self, key: &str) -> PluginResult<()> {
        Ok(self.parts.store.delete_data(self.id(), key).await?)
    }

    /// 发布广播事件。
    pub fn emit(&self, event: EventType, data: Value) {
        self.parts.bus.post(event, Some(data), None);
    }

    /// 发送通知；没有链接时指向本插件的页面（Python `post_message`）。
    pub async fn notify(&self, mut message: Message) {
        if message.link.as_deref().is_none_or(str::is_empty) {
            message.link = self.parts.host.plugin_link(self.id());
        }
        self.parts.host.notify(message).await;
    }

    /// 发送网页端的系统消息。
    pub fn alert(&self, title: &str, text: &str) {
        self.parts.host.alert(title, text);
    }

    /// 过 `delay` 再执行一段代码，不出现在定时服务列表里（对应 Python 插件自带的一次性调度器）。
    ///
    /// 同名任务排队执行；配置重新保存或插件停用后，还没开始的不再执行。
    pub fn later<F>(&self, name: &str, delay: Duration, future: F)
    where
        F: Future<Output = PluginResult<()>> + Send + 'static,
    {
        let scope = Arc::clone(&self.parts.scope);
        let mut retired = self.parts.retired.clone();
        let queue = scope.queue(name);
        let (id, name) = (self.id().to_owned(), name.to_owned());
        let runner = Arc::clone(&scope);
        let _ = scope.spawn(async move {
            let ready = async {
                tokio::time::sleep(delay).await;
                queue.lock_owned().await
            };
            // 发送端随插件对象一起释放，等同于已被替换。
            let turn = tokio::select! {
                biased;
                _ = retired.wait_for(|retired| *retired) => return,
                turn = ready => turn,
            };
            if let Err(cause) = runner.call(&name, future).await {
                error!("插件 {id} {name}失败：{cause}");
            }
            drop(turn);
        });
    }

    /// 停用或停机时完成；长任务在步骤之间等待它，可以自己收尾。
    pub async fn stopped(&self) {
        let mut signal = self.parts.scope.stop_signal();
        let _ = signal.wait_for(|stopping| *stopping).await;
    }

    /// 是否已经要求停止。
    #[must_use]
    pub fn is_stopping(&self) -> bool {
        *self.parts.scope.stop_signal().borrow()
    }
}
