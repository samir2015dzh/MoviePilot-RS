//! 自动登录的停手记录：每个站点最近一次登录的日期、连续失败次数，以及是否已经通知停手。
//!
//! 存在 `SiteRefresh` 的插件数据 [`KEY`] 里，重启不清零；里面没有账号、密码或由它们算出来的东西。

use mp_plugin::{PluginResult, PluginStore};
use serde_json::{Map, Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;

/// 数据键；原插件没有这个键，退回 Python 版时不受影响。
const KEY: &str = "login_guard";
/// 连续失败几次后停手。
pub(crate) const LIMIT: u64 = 3;

/// 不能登录的原因。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// 今天已经登录过一次。
    Today,
    /// 连续失败太多次，已经停手。
    Stopped,
}

/// 停手记录的读写；签到确认站点已登录时也要改，所以两个插件共用。
pub(crate) struct Guard {
    store: PluginStore,
    /// 全部站点记在同一项数据里，读改写要排队。
    turn: Mutex<()>,
}

fn fails(entry: &Value) -> u64 {
    entry["fails"].as_u64().unwrap_or(0)
}

impl Guard {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self {
            store: PluginStore::new(pool),
            turn: Mutex::default(),
        }
    }

    async fn load(&self) -> PluginResult<Map<String, Value>> {
        match self.store.data(super::ID, KEY).await? {
            Some(Value::Object(entries)) => Ok(entries),
            _ => Ok(Map::new()),
        }
    }

    async fn save(&self, entries: Map<String, Value>) -> PluginResult<()> {
        let entries = Value::Object(entries);
        Ok(self.store.save_data(super::ID, KEY, &entries).await?)
    }

    /// 能不能登录；不改记录。
    pub(crate) async fn check(&self, site: i64, today: &str) -> PluginResult<Option<Refusal>> {
        let entries = self.load().await?;
        Ok(entries
            .get(&site.to_string())
            .and_then(|entry| refusal(entry, today)))
    }

    /// 登录之前先记一次失败，登录成功再清掉：中途停机或崩溃也算用掉了这一次。写不进去就不能登录。
    pub(crate) async fn begin(&self, site: i64, today: &str) -> PluginResult<Option<Refusal>> {
        let _turn = self.turn.lock().await;
        let mut entries = self.load().await?;
        let entry = entries.entry(site.to_string()).or_insert(Value::Null);
        if let Some(refusal) = refusal(entry, today) {
            return Ok(Some(refusal));
        }
        *entry = json!({"date": today, "fails": fails(entry) + 1, "notified": false});
        self.save(entries).await?;
        Ok(None)
    }

    /// 这个站点已经停手、还没有通知过时返回 `true`，并记下已通知。
    pub(crate) async fn announce(&self, site: i64) -> PluginResult<bool> {
        let _turn = self.turn.lock().await;
        let mut entries = self.load().await?;
        let Some(entry) = entries.get_mut(&site.to_string()) else {
            return Ok(false);
        };
        if fails(entry) < LIMIT || entry["notified"] == true || !entry.is_object() {
            return Ok(false);
        }
        entry["notified"] = json!(true);
        self.save(entries).await?;
        Ok(true)
    }

    /// 站点确实处于登录状态：连续失败从头算起。当天登录过的日期留着，一天仍然最多一次。
    pub(crate) async fn recovered(&self, sites: &[i64]) -> PluginResult<()> {
        self.edit(sites, |entry| {
            let changed = fails(entry) > 0;
            if changed {
                *entry = json!({"date": entry["date"], "fails": 0, "notified": false});
            }
            changed
        })
        .await
    }

    /// 所有者改了这个站点的账号：全部从头算起，当天也可以再登录一次。
    pub(crate) async fn reset(&self, sites: &[i64]) -> PluginResult<()> {
        self.edit(sites, |entry| {
            *entry = Value::Null;
            true
        })
        .await
    }

    async fn edit(&self, sites: &[i64], change: impl Fn(&mut Value) -> bool) -> PluginResult<()> {
        let _turn = self.turn.lock().await;
        let mut entries = self.load().await?;
        let mut changed = false;
        for site in sites {
            if let Some(entry) = entries.get_mut(&site.to_string()) {
                changed |= change(entry);
            }
        }
        if changed {
            entries.retain(|_, entry| entry.is_object());
            self.save(entries).await?;
        }
        Ok(())
    }

    /// 有记录的站点。
    pub(crate) async fn sites(&self) -> PluginResult<Vec<i64>> {
        let entries = self.load().await?;
        Ok(entries.keys().filter_map(|key| key.parse().ok()).collect())
    }
}

fn refusal(entry: &Value, today: &str) -> Option<Refusal> {
    if fails(entry) >= LIMIT {
        Some(Refusal::Stopped)
    } else if entry["date"] == today {
        Some(Refusal::Today)
    } else {
        None
    }
}
