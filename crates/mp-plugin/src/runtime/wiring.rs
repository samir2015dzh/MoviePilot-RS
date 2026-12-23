//! 把插件接到事件总线、定时服务与日志。

use std::sync::Arc;

use indexmap::IndexMap;
use jiff::Timestamp;
use mp_runtime::event::{Event, EventHandler, HandlerError};
use mp_runtime::scheduler::{CatalogEntry, JobFailure, JobFn, JobSpec, Scheduler};
use tracing::{Instrument, error, warn};

use super::{PluginRuntime, Running, class_id, handler_id, upgrade};
use crate::manifest::Manifest;
use crate::plugin::{PluginResult, Service};
use crate::scope::{lock, plugin_span};

impl PluginRuntime {
    // ------------------------------------------------------------------
    // 事件
    // ------------------------------------------------------------------

    /// 登记事件监听，先处于停用状态；重复登记不起作用。
    pub(super) fn listen(&self, id: &str, manifest: &'static Manifest) {
        if !lock(&self.inner.listening).insert(id.to_owned()) {
            return;
        }
        lock(&self.inner.known).insert(id.to_owned(), manifest);
        let class = class_id(id);
        self.inner.bus.disable_class(&class);
        for subscription in manifest.events {
            let runtime = Arc::downgrade(&self.inner);
            let owner = id.to_owned();
            let handler =
                EventHandler::asynchronous(handler_id(id, subscription.method), move |event| {
                    let (runtime, owner, event) = (runtime.clone(), owner.clone(), event.clone());
                    Box::pin(async move {
                        let Some(this) = upgrade(&runtime) else {
                            return Ok(());
                        };
                        this.deliver(&owner, event).await.map_err(HandlerError::new)
                    })
                })
                .with_class(class.clone())
                .with_owner(manifest.name);
            self.inner
                .bus
                .add_listener(subscription.event, handler, None);
        }
    }

    async fn deliver(&self, id: &str, event: Event) -> PluginResult<()> {
        let Some(running) = self.running(id) else {
            return Ok(());
        };
        let plugin = running.plugin();
        running
            .scope
            .call("处理事件", async move { plugin.on_event(&event).await })
            .await
    }

    // ------------------------------------------------------------------
    // 定时服务
    // ------------------------------------------------------------------

    /// 接到定时服务：重建定时服务时由这里给出全部插件任务。在定时服务初始化之前调用一次。
    pub fn attach(&self, scheduler: &Scheduler) {
        if self.inner.scheduler.set(scheduler.clone()).is_err() {
            return;
        }
        let runtime = Arc::downgrade(&self.inner);
        scheduler.add_catalog(Arc::new(move |_| {
            let Some(this) = upgrade(&runtime) else {
                return Vec::new();
            };
            let all = this.all_running();
            all.iter().flat_map(|(id, _)| this.entries(id)).collect()
        }));
    }

    /// 启用中的插件声明的服务。
    pub(crate) fn services(&self, id: &str) -> Vec<Service> {
        let Some(running) = self.running(id) else {
            return Vec::new();
        };
        let plugin = running.plugin();
        // 在插件的日志归属里执行。
        let listing = || plugin_span(id).in_scope(|| plugin.enabled().then(|| plugin.services()));
        // 不能让一个插件的崩溃中断定时服务的重建。
        let listed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(listing));
        listed
            .unwrap_or_else(|_| {
                plugin_span(id).in_scope(|| error!("获取插件 {id} 服务出错：内部错误"));
                None
            })
            .unwrap_or_default()
    }

    fn entries(&self, id: &str) -> Vec<CatalogEntry> {
        let Some(running) = self.running(id) else {
            return Vec::new();
        };
        let mut entries: IndexMap<String, CatalogEntry> = IndexMap::new();
        for service in self.services(id) {
            // Python 把 `|` 之后的部分当作同一任务的不同计划，但后登记的会先移除前一个，只有最后一个生效。
            let name = service.id.split('|').next().unwrap_or_default();
            let job_id = format!("{id}_{name}");
            let schedule = service.trigger.schedule();
            let runtime = Arc::downgrade(&self.inner);
            let owner = id.to_owned();
            let service_id = service.id.clone();
            let func = JobFn::asynchronous(move |_| {
                let (runtime, owner, service) =
                    (runtime.clone(), owner.clone(), service_id.clone());
                async move {
                    let Some(this) = upgrade(&runtime) else {
                        return Ok(());
                    };
                    let done = this.run_service(&owner, service).await;
                    done.map_err(JobFailure::error)
                }
            });
            let timeout = service.timeout.map_or(0, |limit| limit.as_secs());
            let spec = JobSpec::new(&job_id, service.name, func, format!("plugin:{id}"))
                .with_provider(running.name.as_str())
                .with_timeout(Some(timeout));
            entries.shift_remove(&job_id);
            entries.insert(job_id, CatalogEntry::scheduled(spec, schedule));
        }
        entries.into_values().collect()
    }

    async fn run_service(&self, id: &str, service: String) -> PluginResult<()> {
        let Some(running) = self.running(id) else {
            return Ok(());
        };
        let plugin = running.plugin();
        running
            .scope
            .call("执行定时服务", async move {
                plugin.run_service(&service).await
            })
            .await
    }

    pub(super) fn unschedule(&self, id: &str) {
        let known = lock(&self.inner.jobs).remove(id);
        if let Some(scheduler) = self.inner.scheduler.get() {
            for job in known.into_iter().flatten() {
                scheduler.remove_job(&job);
            }
        }
    }

    pub(super) fn schedule(&self, id: &str) {
        self.unschedule(id);
        let entries = self.entries(id);
        let names = entries
            .iter()
            .map(|entry| entry.spec.job_id.clone())
            .collect();
        lock(&self.inner.jobs).insert(id.to_owned(), names);
        if let Some(scheduler) = self.inner.scheduler.get() {
            for entry in entries {
                // 定时服务还没启动时不接受登记，启动时会从目录里取。
                let _ = scheduler.add_job(entry);
            }
        }
    }

    // ------------------------------------------------------------------
    // 日志等级
    // ------------------------------------------------------------------

    /// 启动时恢复各实例的日志等级。
    pub(super) async fn warm_log_levels(&self) {
        let Some(log) = self.log() else {
            return;
        };
        let rows = match self.inner.store.instances().await {
            Ok(rows) => rows,
            Err(cause) => {
                warn!("读取插件日志等级失败：{cause}");
                return;
            }
        };
        for row in rows {
            let Some(level) = row.log_level.as_deref().filter(|level| !level.is_empty()) else {
                continue;
            };
            let expires_at = row.log_expires_at.as_deref().filter(|at| !at.is_empty());
            let expires_at = expires_at.map(str::parse::<Timestamp>).transpose();
            // 失效时间读不出来时不恢复，避免临时调高的等级一直留着。
            let Ok(expires_at) = expires_at else {
                warn!(
                    "插件实例 {} 的日志等级失效时间无效，已忽略",
                    row.instance_id
                );
                continue;
            };
            if let Err(cause) =
                log.set_plugin_instance_log_level(&row.instance_id, level, expires_at)
            {
                warn!("恢复插件实例 {} 的日志等级失败：{cause}", row.instance_id);
            }
        }
    }

    /// 在插件的日志范围内执行一次调用，供视图使用。
    pub(crate) async fn call<T, F>(
        &self,
        running: &Running,
        what: &str,
        future: F,
    ) -> PluginResult<T>
    where
        T: Send + 'static,
        F: Future<Output = PluginResult<T>> + Send + 'static,
    {
        running
            .scope
            .call(what, future)
            .instrument(running.scope.span())
            .await
    }
}
