//! 交互会话的存放（Python `_ExpiringUserInteractionStore`）：每个用户同时只有一个会话，24 小时后过期。
//!
//! 与 Python 不同：会话属于“渠道 + 来源 + 用户”。Python 只按用户标识区分，两个渠道里标识相同的两个人会共用会话。

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use jiff::{SignedDuration, Timestamp};
use mp_runtime::clock::Clock;

use crate::context::{ChatChannel, Context};

/// 会话有效期。
const TTL: SignedDuration = SignedDuration::from_hours(24);

/// 会话的归属。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Owner {
    channel: Option<ChatChannel>,
    source: Option<String>,
    user: String,
}

impl From<&Context> for Owner {
    fn from(context: &Context) -> Self {
        Self {
            channel: context.channel,
            source: context.source.clone(),
            user: context.user_text(),
        }
    }
}

/// 一个交互会话；同一会话的操作依次修改状态。
#[derive(Debug)]
pub struct Session<T> {
    /// 按钮回调使用的会话编号。
    pub id: String,
    /// 创建时间。
    pub created_at: Timestamp,
    owner: Owner,
    /// 会话状态。
    pub state: tokio::sync::Mutex<T>,
}

struct Tables<T> {
    by_id: HashMap<String, Arc<Session<T>>>,
    by_owner: HashMap<Owner, String>,
}

/// 会话表。
pub struct SessionStore<T> {
    clock: Arc<dyn Clock>,
    tables: Mutex<Tables<T>>,
}

impl<T> std::fmt::Debug for SessionStore<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore").finish_non_exhaustive()
    }
}

impl<T> SessionStore<T> {
    /// 空表。
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            tables: Mutex::new(Tables {
                by_id: HashMap::new(),
                by_owner: HashMap::new(),
            }),
        }
    }

    /// 取得已清理过期会话的表。
    fn tables(&self) -> MutexGuard<'_, Tables<T>> {
        let mut tables = self.tables.lock().unwrap_or_else(PoisonError::into_inner);
        let now = self.clock.now();
        let Tables { by_id, by_owner } = &mut *tables;
        by_id.retain(|_, session| now.duration_since(session.created_at) <= TTL);
        by_owner.retain(|_, id| by_id.contains_key(id));
        tables
    }

    /// 为用户创建会话，替换其上一个会话。
    pub fn create(&self, context: &Context, state: T) -> Arc<Session<T>> {
        let owner = Owner::from(context);
        let session = Arc::new(Session {
            id: new_id(),
            created_at: self.clock.now(),
            owner: owner.clone(),
            state: tokio::sync::Mutex::new(state),
        });
        let mut tables = self.tables();
        if let Some(old) = tables.by_owner.insert(owner, session.id.clone()) {
            tables.by_id.remove(&old);
        }
        tables
            .by_id
            .insert(session.id.clone(), Arc::clone(&session));
        session
    }

    /// 用户当前的会话。
    #[must_use]
    pub fn current(&self, context: &Context) -> Option<Arc<Session<T>>> {
        let tables = self.tables();
        let id = tables.by_owner.get(&Owner::from(context))?;
        tables.by_id.get(id).cloned()
    }

    /// 按编号取会话；不属于该用户时为 `None`。
    #[must_use]
    pub fn find(&self, id: &str, context: &Context) -> Option<Arc<Session<T>>> {
        let tables = self.tables();
        let session = tables.by_id.get(id)?;
        (session.owner == Owner::from(context)).then(|| Arc::clone(session))
    }

    /// 结束会话。
    pub fn remove(&self, session: &Session<T>) {
        let mut tables = self.tables();
        tables.by_id.remove(&session.id);
        if tables.by_owner.get(&session.owner) == Some(&session.id) {
            tables.by_owner.remove(&session.owner);
        }
    }
}

/// `uuid4().hex[:12]`。
fn new_id() -> String {
    let mut id = mp_runtime::event::uuid4();
    id.retain(|c| c != '-');
    id.truncate(12);
    id
}

#[cfg(test)]
mod tests {
    use mp_runtime::clock::ManualClock;
    use serde_json::{Value, json};

    use super::*;

    fn context(channel: ChatChannel, source: &str, userid: Value) -> Context {
        Context {
            channel: Some(channel),
            source: Some(source.into()),
            userid,
            username: None,
            message_id: Value::Null,
            chat_id: None,
        }
    }

    #[test]
    fn sessions_belong_to_one_user_and_expire() {
        let clock = Arc::new(ManualClock::new("2026-03-05T00:00:00Z".parse().unwrap()));
        let store = SessionStore::new(Arc::clone(&clock) as _);
        let alice = context(ChatChannel::Telegram, "电报", json!(7));
        let first = store.create(&alice, 1);
        assert_eq!(first.id.len(), 12);
        // 标识文本相同即同一用户；换渠道、换实例、换用户都不是。
        let same = context(ChatChannel::Telegram, "电报", json!("7"));
        assert!(store.find(&first.id, &same).is_some());
        for other in [
            context(ChatChannel::Wechat, "电报", json!(7)),
            context(ChatChannel::Telegram, "另一个", json!(7)),
            context(ChatChannel::Telegram, "电报", json!(8)),
        ] {
            assert!(store.find(&first.id, &other).is_none());
            assert!(store.current(&other).is_none());
        }
        let second = store.create(&alice, 2);
        assert!(store.find(&first.id, &alice).is_none());
        // 迟到的旧会话清理不影响新会话。
        store.remove(&first);
        assert_eq!(store.current(&alice).unwrap().id, second.id);
        clock.advance(SignedDuration::from_hours(24));
        assert!(store.current(&alice).is_some());
        clock.advance(SignedDuration::from_secs(1));
        assert!(store.current(&alice).is_none());
        assert!(store.find(&second.id, &alice).is_none());
    }
}
