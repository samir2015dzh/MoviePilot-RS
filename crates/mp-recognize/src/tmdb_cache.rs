//! TMDB 识别缓存（Python `app/modules/themoviedb/cache.py` 的 `TmdbCache`）。
//!
//! 键为 `[类型][TMDB_LOCALE]{TMDB 标识或名称}-{年份}-{起始季}`（`None` 写成 `None`），值为
//! `{id, type, year, title, poster_path, backdrop_path}`；确认未命中写 `{"id": 0}`，存活
//! `EMPTY_RESULT_CACHE_TTL` 秒；网络失败（结果为 `None`）不写。元数据为电视剧而结果是电影时视为冲突：
//! 读取时丢弃该条目，写入时拒绝。
//!
//! 持久化：只保存未过期的有效条目（`id` 为真）及其过期时刻（Unix 秒），格式为 JSON
//! `{"version": 1, "items": {键: {"value": 值, "expires_at": 秒}}}`，写在 `{CACHE_PATH}/recognize/tmdb.json`
//! （Python 用 pickle 写 `recognize/tmdb`，两者文件不互通，见 crate 文档“有意差异”）。在 `clear`、`delete`、
//! [`TmdbCache::save`] 与析构时保存；构造时恢复，剩余存活时间向上取整到秒。

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use mp_media::cache::TlruCache;
use mp_media::text::{prefix_chars, truthy};
use mp_meta::{MediaSource, MediaType, MetaInfo};
use serde_json::{Map, Value, json};

/// 持久化格式版本。
pub const PERSISTENCE_VERSION: i64 = 1;

/// 识别缓存配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TmdbCacheConfig {
    /// 容量（`CONF.tmdb`）
    pub maxsize: usize,
    /// 有效结果存活时间（`CONF.meta`）
    pub ttl: Duration,
    /// 未命中存活时间（`EMPTY_RESULT_CACHE_TTL`）
    pub empty_ttl: Duration,
    /// 键中的语言（`TMDB_LOCALE`）
    pub locale: String,
    /// 持久化文件；`None` 时不持久化
    pub path: Option<PathBuf>,
}

impl TmdbCacheConfig {
    /// 由部署配置构造（持久化到 `{CACHE_PATH}/recognize/tmdb.json`）。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        let conf = settings.conf();
        Self {
            maxsize: usize::try_from(conf.tmdb).unwrap_or(0),
            ttl: mp_media::cache::seconds(conf.meta),
            empty_ttl: mp_media::cache::seconds(settings.empty_result_cache_ttl),
            locale: settings.tmdb_locale.clone(),
            path: Some(settings.cache_path().join("recognize").join("tmdb.json")),
        }
    }
}

/// 管理界面条目（`list_items`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CacheItem {
    /// 缓存键
    pub key: String,
    /// TMDB 标识（无效为 0）
    pub tmdb_id: Value,
    /// 标题
    pub title: Value,
    /// 年份
    pub year: Value,
    /// `movie`、`tv` 或 `unknown`
    pub media_type: &'static str,
    /// 海报路径
    pub poster_path: Value,
    /// 背景图路径
    pub backdrop_path: Value,
}

/// TMDB 识别缓存。
#[derive(Debug)]
pub struct TmdbCache {
    config: TmdbCacheConfig,
    cache: TlruCache<Map<String, Value>>,
    expires_at: Mutex<HashMap<String, f64>>,
    dirty: AtomicBool,
    lock: Mutex<()>,
}

fn now_seconds() -> f64 {
    let now = jiff::Timestamp::now();
    #[allow(clippy::cast_precision_loss)]
    let millis = now.as_millisecond() as f64;
    millis / 1000.0
}

fn or_value(value: Option<&Value>, default: Value) -> Value {
    if truthy(value) {
        value.cloned().unwrap_or(default)
    } else {
        default
    }
}

/// `MediaType(value)` 的宽松转换（无效时为 `None`）。
fn media_type_of(value: Option<&Value>) -> Option<MediaType> {
    value.and_then(Value::as_str).and_then(MediaType::from_zh)
}

/// `__is_type_conflicted`：元数据为电视剧、结果为电影且标识为真。
fn is_type_conflicted(
    meta: &MetaInfo,
    media_type: Option<&Value>,
    tmdb_id: Option<&Value>,
) -> bool {
    meta.media_type == MediaType::Tv
        && truthy(tmdb_id)
        && media_type_of(media_type) == Some(MediaType::Movie)
}

fn py_option<T: std::fmt::Display>(value: Option<T>) -> String {
    value.map_or_else(|| "None".to_owned(), |v| v.to_string())
}

impl TmdbCache {
    /// 创建并恢复持久化数据。
    #[must_use]
    pub fn new(config: TmdbCacheConfig) -> Self {
        let cache = Self {
            cache: TlruCache::new(config.maxsize),
            config,
            expires_at: Mutex::new(HashMap::new()),
            dirty: AtomicBool::new(false),
            lock: Mutex::new(()),
        };
        cache.restore();
        cache
    }

    /// 创建时的配置。
    #[must_use]
    pub fn config(&self) -> &TmdbCacheConfig {
        &self.config
    }

    /// 缓存键（`__get_key`）。
    #[must_use]
    pub fn key(&self, meta: &MetaInfo) -> String {
        let media_id = (meta.media_source == Some(MediaSource::TheMovieDb))
            .then(|| meta.media_id.clone())
            .flatten()
            .filter(|id| !id.is_empty());
        format!(
            "[{}][{}]{}-{}-{}",
            meta.media_type.as_str(),
            self.config.locale,
            media_id.unwrap_or_else(|| meta.name()),
            py_option(meta.year.as_deref()),
            py_option(meta.begin_season),
        )
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn expires(&self) -> std::sync::MutexGuard<'_, HashMap<String, f64>> {
        self.expires_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn restore(&self) {
        let Some(path) = &self.config.path else {
            return;
        };
        let Ok(text) = std::fs::read_to_string(path) else {
            return;
        };
        let payload: Value = match serde_json::from_str(&text) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::error!("加载TMDB识别缓存失败：{err}");
                return;
            }
        };
        if payload.get("version").and_then(Value::as_i64) != Some(PERSISTENCE_VERSION) {
            return;
        }
        let Some(items) = payload.get("items").and_then(Value::as_object) else {
            return;
        };
        let now = now_seconds();
        let mut expires = self.expires();
        for (key, item) in items {
            let value = item.get("value").and_then(Value::as_object);
            let expires_at = item.get("expires_at").and_then(Value::as_f64);
            let (Some(value), Some(expires_at)) = (value, expires_at) else {
                self.dirty.store(true, Ordering::SeqCst);
                continue;
            };
            let remaining = expires_at - now;
            if remaining <= 0.0 {
                self.dirty.store(true, Ordering::SeqCst);
                continue;
            }
            self.cache.set(
                key,
                value.clone(),
                Duration::from_secs_f64(remaining.ceil()),
            );
            expires.insert(key.clone(), expires_at);
        }
    }

    fn set_entry(&self, key: &str, value: Map<String, Value>, ttl: Duration) {
        let positive = truthy(value.get("id"));
        let had_positive = !positive
            && self
                .cache
                .get(key)
                .is_some_and(|previous| truthy(previous.get("id")));
        self.cache.set(key, value, ttl);
        self.expires()
            .insert(key.to_owned(), now_seconds() + ttl.as_secs_f64());
        if positive || had_positive {
            self.dirty.store(true, Ordering::SeqCst);
        }
    }

    /// 读取有效缓存（`get`）；没有或冲突时为空对象，冲突条目被删除。
    #[must_use]
    pub fn get(&self, meta: &MetaInfo) -> Map<String, Value> {
        let key = self.key(meta);
        let _guard = self.guard();
        let data = self.cache.get(&key);
        if data.as_ref().is_none_or(Map::is_empty) && self.expires().remove(&key).is_some() {
            self.dirty.store(true, Ordering::SeqCst);
        }
        let Some(data) = data.filter(|data| !data.is_empty()) else {
            return Map::new();
        };
        if is_type_conflicted(meta, data.get("type"), data.get("id")) {
            tracing::warn!("识别缓存类型与元数据冲突，已丢弃并重新识别：{key}");
            self.cache.remove(&key);
            self.expires().remove(&key);
            self.dirty.store(true, Ordering::SeqCst);
            return Map::new();
        }
        data
    }

    /// 按 TMDB 结果更新（`update`）：非空结果写正缓存，空对象写未命中，`None` 不写。
    pub fn update(&self, meta: &MetaInfo, info: Option<&Map<String, Value>>) {
        let key = self.key(meta);
        let Some(info) = info else {
            return;
        };
        let _guard = self.guard();
        if info.is_empty() {
            self.set_entry(&key, json_map(json!({"id": 0})), self.config.empty_ttl);
            return;
        }
        if is_type_conflicted(meta, info.get("media_type"), info.get("id")) {
            tracing::warn!("识别结果类型与元数据冲突，不写入识别缓存：{key}");
            return;
        }
        let movie = media_type_of(info.get("media_type")) == Some(MediaType::Movie);
        let (title_key, date_key) = if movie {
            ("title", "release_date")
        } else {
            ("name", "first_air_date")
        };
        let mut year = info.get(date_key).cloned().unwrap_or(Value::Null);
        if truthy(Some(&year)) {
            year = match &year {
                Value::String(text) => Value::String(prefix_chars(text, 4).to_owned()),
                other => other.clone(),
            };
        }
        let get = |key: &str| info.get(key).cloned().unwrap_or(Value::Null);
        let value = json!({
            "id": get("id"),
            "type": get("media_type"),
            "year": year,
            "title": get(title_key),
            "poster_path": get("poster_path"),
            "backdrop_path": get("backdrop_path"),
        });
        self.set_entry(&key, json_map(value), self.config.ttl);
    }

    /// 未过期条目（键与值，按最近使用顺序）。
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Map<String, Value>)> {
        self.cache
            .items()
            .into_iter()
            .map(|(key, value, _)| (key, value))
            .collect()
    }

    /// 管理界面条目，按键排序（`list_items`）。
    #[must_use]
    pub fn list_items(&self) -> Vec<CacheItem> {
        let _guard = self.guard();
        let mut items: Vec<CacheItem> = self
            .entries()
            .into_iter()
            .map(|(key, value)| CacheItem {
                key,
                tmdb_id: or_value(value.get("id"), json!(0)),
                title: or_value(value.get("title"), json!("")),
                year: or_value(value.get("year"), json!("")),
                media_type: media_type_of(value.get("type"))
                    .and_then(crate::identity::type_to_agent)
                    .unwrap_or("unknown"),
                poster_path: or_value(value.get("poster_path"), json!("")),
                backdrop_path: or_value(value.get("backdrop_path"), json!("")),
            })
            .collect();
        items.sort_by(|a, b| a.key.cmp(&b.key));
        items
    }

    /// 删除指定条目并立即保存（`delete`），返回删除的值。
    pub fn delete(&self, key: &str) -> Map<String, Value> {
        let _guard = self.guard();
        match self.cache.get(key).filter(|data| !data.is_empty()) {
            Some(data) => {
                self.cache.remove(key);
                self.expires().remove(key);
                self.dirty.store(true, Ordering::SeqCst);
                self.save_locked(true);
                data
            }
            None => Map::new(),
        }
    }

    /// 修改条目标题并重置存活时间（`modify`）。
    pub fn modify(&self, key: &str, title: &str) -> Map<String, Value> {
        let _guard = self.guard();
        match self.cache.get(key).filter(|data| !data.is_empty()) {
            Some(mut data) => {
                data.insert("title".into(), Value::String(title.to_owned()));
                self.set_entry(key, data.clone(), self.config.ttl);
                data
            }
            None => Map::new(),
        }
    }

    /// 清空并立即保存（`clear`）。
    pub fn clear(&self) {
        let _guard = self.guard();
        self.cache.clear();
        self.expires().clear();
        self.dirty.store(true, Ordering::SeqCst);
        self.save_locked(true);
    }

    /// 保存持久化数据（`save`）；`force` 为假且无变更时跳过。
    pub fn save(&self, force: bool) {
        let _guard = self.guard();
        self.save_locked(force);
    }

    fn save_locked(&self, force: bool) {
        let Some(path) = &self.config.path else {
            return;
        };
        let now = now_seconds();
        let entries = self.entries();
        let mut items = Map::new();
        {
            let mut expires = self.expires();
            let before = expires.len();
            expires.retain(|key, _| entries.iter().any(|(k, _)| k == key));
            if expires.len() != before {
                self.dirty.store(true, Ordering::SeqCst);
            }
            for (key, value) in &entries {
                if !truthy(value.get("id")) {
                    continue;
                }
                let expires_at = *expires.entry(key.clone()).or_insert_with(|| {
                    self.dirty.store(true, Ordering::SeqCst);
                    now + self.config.ttl.as_secs_f64()
                });
                if expires_at <= now {
                    continue;
                }
                items.insert(
                    key.clone(),
                    json!({"value": value, "expires_at": expires_at}),
                );
            }
        }
        if !force && !self.dirty.load(Ordering::SeqCst) {
            return;
        }
        let payload = json!({"version": PERSISTENCE_VERSION, "items": items});
        let result = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(path, payload.to_string()));
        match result {
            Ok(()) => self.dirty.store(false, Ordering::SeqCst),
            Err(err) => tracing::error!("保存TMDB识别缓存失败：{err}"),
        }
    }
}

impl Drop for TmdbCache {
    fn drop(&mut self) {
        self.save_locked(false);
    }
}

fn json_map(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(path: Option<PathBuf>) -> TmdbCacheConfig {
        TmdbCacheConfig {
            maxsize: 8,
            ttl: Duration::from_secs(100),
            empty_ttl: Duration::from_secs(10),
            locale: "zh".into(),
            path,
        }
    }

    fn meta(name: &str, media_type: MediaType) -> MetaInfo {
        let mut meta = MetaInfo::default();
        meta.media_type = media_type;
        meta.year = Some("1999".into());
        meta.set_name(name);
        meta
    }

    fn info(media_type: &str) -> Map<String, Value> {
        json_map(
            json!({"id": 550, "media_type": media_type, "title": "搏击俱乐部", "name": "剧名",
                        "release_date": "1999-10-15", "first_air_date": "2001-01-01"}),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn keys_ttl_and_conflicts() {
        let cache = TmdbCache::new(config(None));
        let movie = meta("Fight Club", MediaType::Unknown);
        assert_eq!(cache.key(&movie), "[未知][zh]Fight Club-1999-None");
        cache.update(&movie, Some(&info("电影")));
        assert_eq!(cache.get(&movie)["title"], json!("搏击俱乐部"));
        // 网络失败不写，未命中写 {"id": 0} 并按短 TTL 过期
        let missing = meta("Missing", MediaType::Movie);
        cache.update(&missing, None);
        assert!(cache.get(&missing).is_empty());
        cache.update(&missing, Some(&Map::new()));
        assert_eq!(cache.get(&missing), json_map(json!({"id": 0})));
        tokio::time::advance(Duration::from_secs(11)).await;
        assert!(cache.get(&missing).is_empty());
        // 电视剧元数据拒绝写入电影结果
        let tv = meta("Fight Club", MediaType::Tv);
        cache.update(&tv, Some(&info("电影")));
        assert!(cache.get(&tv).is_empty());
        cache.update(&tv, Some(&info("电视剧")));
        assert_eq!(cache.get(&tv)["year"], json!("2001"));
        assert_eq!(cache.list_items().len(), 2);
        assert_eq!(
            cache.modify(&cache.key(&tv), "新标题")["title"],
            json!("新标题")
        );
        assert_eq!(cache.delete(&cache.key(&tv))["id"], json!(550));
        assert!(cache.delete("nothing").is_empty());
    }

    #[test]
    fn persistence_round_trip() {
        let dir = std::env::temp_dir().join(format!("mp-recognize-cache-{}", std::process::id()));
        let path = dir.join("recognize").join("tmdb.json");
        {
            let cache = TmdbCache::new(config(Some(path.clone())));
            cache.update(&meta("Fight Club", MediaType::Movie), Some(&info("电影")));
            cache.update(&meta("Missing", MediaType::Movie), Some(&Map::new()));
            cache.save(false);
        }
        let restored = TmdbCache::new(config(Some(path.clone())));
        let entries = restored.entries();
        assert_eq!(entries.len(), 1, "只持久化有效结果");
        assert_eq!(entries[0].0, "[电影][zh]Fight Club-1999-None");
        restored.clear();
        drop(restored);
        assert!(TmdbCache::new(config(Some(path))).entries().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
