//! 处理期间在渠道里显示“正在输入”（Python `Telegram.start_typing`、`stop_typing`）；目前只有 Telegram 支持。

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use mp_notify::config::NotifyClient;
use tokio::task::AbortHandle;

use crate::channel::ChannelKind;
use crate::service::MessageService;

/// 各会话正在显示的输入状态；同一会话只保留最新的一个。
static ACTIVE: LazyLock<Mutex<HashMap<(String, String), AbortHandle>>> =
    LazyLock::new(Mutex::default);

/// 输入状态；丢弃即停止。
#[derive(Debug)]
pub struct Typing {
    key: (String, String),
    handle: AbortHandle,
}

impl Drop for Typing {
    fn drop(&mut self) {
        self.handle.abort();
        let mut active = ACTIVE.lock().unwrap_or_else(PoisonError::into_inner);
        if active
            .get(&self.key)
            .is_some_and(|handle| handle.id() == self.handle.id())
        {
            active.remove(&self.key);
        }
    }
}

impl MessageService {
    /// 开始显示输入状态，目标是原会话或用户最近的会话；渠道不支持时为 `None`。
    #[must_use]
    pub fn start_typing(
        &self,
        kind: ChannelKind,
        source: &str,
        chat_id: Option<&str>,
        userid: Option<&str>,
    ) -> Option<Typing> {
        let channel = self.find_channel(kind, source)?;
        let NotifyClient::Telegram(client) = &channel.instance.client else {
            return None;
        };
        let chat = client.typing_target(chat_id, userid)?;
        let key = (channel.id().to_owned(), chat.clone());
        let instance = Arc::clone(&channel.instance);
        let handle = tokio::spawn(async move {
            if let NotifyClient::Telegram(client) = &instance.client {
                client.keep_typing(&chat).await;
            }
        })
        .abort_handle();
        let previous = ACTIVE
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(key.clone(), handle.clone());
        if let Some(previous) = previous {
            previous.abort();
        }
        Some(Typing { key, handle })
    }
}
