//! 给 Outbox 用：哪些插件处理器现在可以收子投递，哪些要等一等。

use std::time::Duration;

use mp_runtime::event::EventType;

use super::{PluginRuntime, Status, handler_id};
use crate::manifest::Manifest;
use crate::scope::lock;

impl PluginRuntime {
    /// 等启动时的加载与正在做的变更结束，最多等 `within`；返回是否已经结束。
    pub async fn settled(&self, within: Duration) -> bool {
        let mut loaded = self.inner.loaded.subscribe();
        let wait = async {
            let done = loaded.wait_for(|loaded| *loaded).await.is_ok();
            self.inner.admission.idle().await;
            done
        };
        tokio::time::timeout(within, wait).await.unwrap_or(false)
    }

    /// 有没有插件正在加载、重载或停下；这时旧的已经停用、新的还没启用，看不出谁该收到事件。
    #[must_use]
    pub fn changing(&self) -> bool {
        self.inner.admission.busy()
    }

    /// 可以收子投递的处理器标识：已经登记监听的，包括停用的（收到时跳过）。正在加载的、等级不够的不在内，留给它们的继续等待。
    #[must_use]
    pub fn deliverable_handlers(&self) -> Vec<String> {
        let ids: Vec<String> = lock(&self.inner.listening).iter().cloned().collect();
        let mut handlers = Vec::new();
        for id in ids {
            if matches!(
                self.status(&id),
                Some(Status::Ready | Status::BlockedByPolicy)
            ) {
                continue;
            }
            if let Some(manifest) = self.known(&id) {
                let events = manifest.events.iter();
                handlers.extend(events.map(|entry| handler_id(&id, entry.method)));
            }
        }
        handlers
    }

    /// 应当加载、只是站点认证等级还不够的插件里，订阅了 `event` 的处理器标识。启动时要先联网认证，等级够之前发生的事件也留给它们。
    #[must_use]
    pub fn waiting_handlers(&self, event: EventType) -> Vec<String> {
        let ids: Vec<String> = {
            let state = lock(&self.inner.state);
            let blocked = state.statuses.iter();
            let blocked = blocked.filter(|(_, status)| **status == Status::BlockedByPolicy);
            blocked.map(|(id, _)| id.clone()).collect()
        };
        let mut handlers = Vec::new();
        for id in ids {
            if let Some(manifest) = self.known(&id) {
                let events = manifest.events.iter().filter(|entry| entry.event == event);
                handlers.extend(events.map(|entry| handler_id(&id, entry.method)));
            }
        }
        handlers
    }

    pub(super) fn known(&self, id: &str) -> Option<&'static Manifest> {
        let known = lock(&self.inner.known).get(id).copied();
        known.or_else(|| self.manifest(id))
    }
}
