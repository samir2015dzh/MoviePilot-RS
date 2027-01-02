//! TMDB 识别缓存（Python `app/modules/themoviedb/cache.py` 的 `TmdbCache`）。
//!
//! 键为 `[类型][TMDB_LOCALE]{TMDB 标识或名称}-{年份}-{起始季}`（`None` 写成 `None`），值为
//! `{id, type, year, title, poster_path, backdrop_path}`；确认未命中写 `{"id": 0}`，存活
//! `EMPTY_RESULT_CACHE_TTL` 秒，放在单独的区域，不占有效结果的容量；同一键只会在其中一处。网络失败（结果为 `None`）不写。元数据为电视剧而结果是电影时视为冲突：
//! 读取时丢弃该条目，写入时拒绝。
//!
//! 持久化：只保存未过期的有效条目（`id` 为真）及其过期时刻（Unix 秒），格式为 JSON
//! `{"version": 1, "items": {键: {"value": 值, "expires_at": 秒}}}`，写在 `{CACHE_PATH}/recognize/tmdb.json`
//! （Python 用 pickle 写 `recognize/tmdb`，两者文件不互通，见 crate 文档“有意差异”）。在 `clear`、`delete`、
//! [`TmdbCache::save`] 与析构时保存；构造时恢复，剩余存活时间向上取整到秒。
//!
//! 写文件不占用读写缓存的锁：先在锁内取出当时的条目，再写临时文件并改名。各次保存排队进行，条目在轮到自己时才取，
//! 后写的总是较新的内容，删除或清空返回之后不会再有旧内容写回。配置变更换新缓存用 [`TmdbCache::replaced`]：
//! 旧缓存从此不再写文件，进行中的请求对它的删除与清空转给新缓存。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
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

/// 未命中区域的容量是有效结果的几倍：一轮刷新的未命中很多，共用容量会把有效结果挤出去（官方 691689243）。
const NEGATIVE_CAPACITY_FACTOR: usize = 4;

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
    /// 有效结果
    cache: TlruCache<Map<String, Value>>,
    /// 未命中，不写文件
    negative: TlruCache<Map<String, Value>>,
    expires_at: Mutex<HashMap<String, f64>>,
    dirty: AtomicBool,
    lock: Mutex<()>,
    /// 保存文件的顺序锁，同时保护接替自己的新缓存；先取它再取 `lock`，只在可以阻塞的线程上持有。
    persist: Mutex<Option<Arc<TmdbCache>>>,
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

/// 按名称识别的结果年份是否与元数据年份不符：整剧首播年和目标季的首播年都对不上才算。
///
/// `cache_year` 为结果的四位上映或首播年份；元数据指定了 TMDB 编号、或任一侧没有年份时不比较。
fn year_mismatched(meta: &MetaInfo, info: &Map<String, Value>, cache_year: &Value) -> bool {
    let explicit = meta
        .media_source
        .as_ref()
        .is_some_and(|source| source.as_str() == "themoviedb")
        && meta.media_id.as_deref().is_some_and(|id| !id.is_empty());
    let meta_year = meta.year.as_deref().map(|year| prefix_chars(year, 4));
    let (Some(meta_year), Some(cache_year)) = (
        meta_year.filter(|year| !year.is_empty()),
        cache_year.as_str().filter(|year| !year.is_empty()),
    ) else {
        return false;
    };
    if explicit || meta_year == cache_year {
        return false;
    }
    let season_matches = media_type_of(info.get("media_type")) == Some(MediaType::Tv)
        && meta.begin_season.is_some_and(|season| {
            info.get("seasons")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|item| item.get("season_number").and_then(Value::as_i64) == Some(season))
                .filter_map(|item| item.get("air_date").and_then(Value::as_str))
                .any(|date| prefix_chars(date, 4) == meta_year)
        });
    !season_matches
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
            negative: TlruCache::new(config.maxsize.saturating_mul(NEGATIVE_CAPACITY_FACTOR)),
            config,
            expires_at: Mutex::new(HashMap::new()),
            dirty: AtomicBool::new(false),
            lock: Mutex::new(()),
            persist: Mutex::new(None),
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

    /// 按新配置换一个缓存：先保存本缓存的变更，新缓存再从文件恢复；之后本缓存不再写文件。
    #[must_use]
    pub fn replaced(&self, config: TmdbCacheConfig) -> Arc<Self> {
        let mut successor = self.persist();
        self.write(false);
        let next = Arc::new(Self::new(config));
        *successor = Some(Arc::clone(&next));
        next
    }

    fn guard(&self) -> MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn persist(&self) -> MutexGuard<'_, Option<Arc<Self>>> {
        self.persist.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn expires(&self) -> MutexGuard<'_, HashMap<String, f64>> {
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

    /// 写入有效结果，并清除同键的未命中。
    fn set_entry(&self, key: &str, value: Map<String, Value>) {
        let ttl = self.config.ttl;
        self.cache.set(key, value, ttl);
        self.negative.remove(key);
        self.expires()
            .insert(key.to_owned(), now_seconds() + ttl.as_secs_f64());
        self.dirty.store(true, Ordering::SeqCst);
    }

    /// 写入未命中，并让同键的有效结果失效。
    fn set_negative(&self, key: &str) {
        self.cache.remove(key);
        if self.expires().remove(key).is_some() {
            self.dirty.store(true, Ordering::SeqCst);
        }
        let miss = json_map(json!({"id": 0}));
        self.negative.set(key, miss, self.config.empty_ttl);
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
            return self.negative.get(&key).unwrap_or_default();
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
            self.set_negative(&key);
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
        if year_mismatched(meta, info, &year) {
            // 名称识别按名称建键，年份不符的映射会污染该名称在该年份下的整季识别；但既然已有识别结果，也不能让
            // 旧的未命中记录继续挡住后续识别。
            self.negative.remove(&key);
            tracing::warn!("识别结果年份与元数据不符，不写入识别缓存：{key}");
            return;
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
        self.set_entry(&key, json_map(value));
    }

    /// 未过期条目（键与值，有效结果在前，各自按最近使用顺序）。
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Map<String, Value>)> {
        self.cache
            .items()
            .into_iter()
            .chain(self.negative.items())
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

    /// 删除指定条目并立即保存（`delete`），返回删除的值；会写文件，须在可以阻塞的线程上调用。
    pub fn delete(&self, key: &str) -> Map<String, Value> {
        let deleted = {
            let _guard = self.guard();
            let missed = self.negative.remove(key);
            let deleted = self.cache.get(key).filter(|data| !data.is_empty());
            if deleted.is_some() {
                self.cache.remove(key);
                self.expires().remove(key);
                self.dirty.store(true, Ordering::SeqCst);
            }
            deleted.or(missed)
        };
        let successor = self.persist();
        if let Some(next) = successor.as_ref() {
            let forwarded = next.delete(key);
            return deleted.unwrap_or(forwarded);
        }
        if deleted.is_some() {
            self.write(true);
        }
        deleted.unwrap_or_default()
    }

    /// 修改条目标题并重置存活时间（`modify`）。
    pub fn modify(&self, key: &str, title: &str) -> Map<String, Value> {
        let _guard = self.guard();
        match self.cache.get(key).filter(|data| !data.is_empty()) {
            Some(mut data) => {
                data.insert("title".into(), Value::String(title.to_owned()));
                self.set_entry(key, data.clone());
                data
            }
            None => Map::new(),
        }
    }

    /// 清空并立即保存（`clear`）；会写文件，须在可以阻塞的线程上调用。
    pub fn clear(&self) {
        {
            let _guard = self.guard();
            self.cache.clear();
            self.negative.clear();
            self.expires().clear();
            self.dirty.store(true, Ordering::SeqCst);
        }
        let successor = self.persist();
        match successor.as_ref() {
            Some(next) => next.clear(),
            None => self.write(true),
        }
    }

    /// 保存持久化数据（`save`）；`force` 为假且无变更时跳过，已被新缓存接替时不写。
    pub fn save(&self, force: bool) {
        let successor = self.persist();
        if successor.is_none() {
            self.write(force);
        }
    }

    /// 要写入文件的条目；不需要写时为 `None`。取出后视为已保存，写入失败再标记为有变更。
    fn snapshot(&self, force: bool) -> Option<Vec<PersistedItem>> {
        let _guard = self.guard();
        let now = now_seconds();
        let entries = self.entries();
        let keys: HashSet<&str> = entries.iter().map(|(key, _)| key.as_str()).collect();
        let mut expires = self.expires();
        let before = expires.len();
        expires.retain(|key, _| keys.contains(key.as_str()));
        let mut changed = expires.len() != before;
        let mut items = Vec::new();
        for (key, value) in entries {
            if !truthy(value.get("id")) {
                continue;
            }
            let expires_at = *expires.entry(key.clone()).or_insert_with(|| {
                changed = true;
                now + self.config.ttl.as_secs_f64()
            });
            if expires_at > now {
                items.push((key, value, expires_at));
            }
        }
        let dirty = self.dirty.swap(false, Ordering::SeqCst);
        (force || changed || dirty).then_some(items)
    }

    /// 写文件；调用方持有 `persist`。
    fn write(&self, force: bool) {
        let Some(path) = &self.config.path else {
            return;
        };
        let Some(items) = self.snapshot(force) else {
            return;
        };
        let items: Map<String, Value> = items
            .into_iter()
            .map(|(key, value, expires_at)| {
                (key, json!({"value": value, "expires_at": expires_at}))
            })
            .collect();
        let payload = json!({"version": PERSISTENCE_VERSION, "items": items});
        if let Err(err) = write_file(path, &payload.to_string()) {
            self.dirty.store(true, Ordering::SeqCst);
            tracing::error!("保存TMDB识别缓存失败：{err}");
        }
    }
}

/// 持久化的一项：键、值与过期时刻。
type PersistedItem = (String, Map<String, Value>, f64);

/// 写同目录的临时文件再改名，中途失败或退出时原文件不变。
fn write_file(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut temporary = path.as_os_str().to_owned();
    temporary.push(".tmp");
    let temporary = PathBuf::from(temporary);
    std::fs::write(&temporary, content)
        .and_then(|()| std::fs::rename(&temporary, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temporary);
        })
}

impl Drop for TmdbCache {
    fn drop(&mut self) {
        self.save(false);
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
        // 年份相差两年的剧集不是同一部，不写入；缓存里已有的未命中也不能留着挡住下一次识别
        cache.update(&tv, Some(&Map::new()));
        cache.update(&tv, Some(&info("电视剧")));
        assert!(cache.get(&tv).is_empty());
        let mut tv = tv;
        tv.year = Some("2001".into());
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

    /// 沙箱目录与其中的缓存文件。
    fn sandbox(label: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("mp-tmdb-{label}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("recognize").join("tmdb.json");
        (dir, path)
    }

    fn persisted(path: &Path) -> Vec<String> {
        let payload: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut keys: Vec<String> = payload["items"]
            .as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect();
        keys.sort();
        keys
    }

    #[test]
    fn deletion_is_persisted_and_not_written_back() {
        let (dir, path) = sandbox("delete");
        let cache = TmdbCache::new(config(Some(path.clone())));
        let (kept, dropped) = (
            meta("Kept", MediaType::Movie),
            meta("Gone", MediaType::Movie),
        );
        for meta in [&kept, &dropped] {
            cache.update(meta, Some(&info("电影")));
        }
        cache.save(false);
        assert_eq!(persisted(&path).len(), 2);
        assert_eq!(cache.delete(&cache.key(&dropped))["id"], json!(550));
        assert_eq!(persisted(&path), [cache.key(&kept)]);
        cache.save(false);
        cache.save(true);
        assert_eq!(persisted(&path), [cache.key(&kept)]);
        cache.clear();
        assert!(persisted(&path).is_empty());
        drop(cache);
        assert!(persisted(&path).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 定时保存、识别写入与删除同时进行：每次删除返回时文件里已经没有该条目，之后也不会再出现。
    #[test]
    fn concurrent_saves_never_restore_deleted_items() {
        const ROUNDS: usize = 60;
        let (dir, path) = sandbox("concurrent");
        let cache = Arc::new(TmdbCache::new(TmdbCacheConfig {
            maxsize: 1024,
            ..config(Some(path.clone()))
        }));
        let running = Arc::new(AtomicBool::new(true));
        std::thread::scope(|scope| {
            for worker in 0..2 {
                let (cache, running) = (Arc::clone(&cache), Arc::clone(&running));
                scope.spawn(move || {
                    let mut number = 0;
                    while running.load(Ordering::SeqCst) {
                        let meta = meta(&format!("w{worker}n{}", number % 200), MediaType::Movie);
                        cache.update(&meta, Some(&info("电影")));
                        cache.save(number % 3 == 0);
                        number += 1;
                    }
                });
            }
            for round in 0..ROUNDS {
                let target = meta(&format!("target{round}"), MediaType::Movie);
                let key = cache.key(&target);
                cache.update(&target, Some(&info("电影")));
                cache.save(false);
                assert!(!cache.delete(&key).is_empty());
                assert!(!persisted(&path).iter().any(|k| k.contains("target")));
            }
            running.store(false, Ordering::SeqCst);
        });
        cache.save(true);
        assert!(!persisted(&path).iter().any(|k| k.contains("target")));
        cache.clear();
        assert!(persisted(&path).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// 配置变更后旧缓存仍被进行中的识别持有：它的写入、保存与析构都不改文件，删除与清空作用于新缓存。
    #[test]
    fn replaced_cache_stops_writing_and_forwards_changes() {
        let (dir, path) = sandbox("replaced");
        let old = TmdbCache::new(config(Some(path.clone())));
        let names = ["A", "B", "C"].map(|name| meta(name, MediaType::Movie));
        for meta in &names {
            old.update(meta, Some(&info("电影")));
        }
        let new = old.replaced(TmdbCacheConfig {
            ttl: Duration::from_secs(200),
            ..config(Some(path.clone()))
        });
        assert_eq!(new.entries().len(), 3, "换新前先保存");
        assert_eq!(old.delete(&old.key(&names[0]))["id"], json!(550));
        assert_eq!(new.entries().len(), 2);
        assert_eq!(persisted(&path).len(), 2);
        assert!(!new.delete(&new.key(&names[1])).is_empty());
        old.update(&meta("Late", MediaType::Movie), Some(&info("电影")));
        old.save(true);
        assert_eq!(persisted(&path), [new.key(&names[2])]);
        old.clear();
        assert!(new.entries().is_empty());
        old.update(&names[0], Some(&info("电影")));
        drop(old);
        assert!(persisted(&path).is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_write_is_retried_and_keeps_the_old_file() {
        let (dir, path) = sandbox("failure");
        let cache = TmdbCache::new(config(Some(path.clone())));
        cache.update(&meta("A", MediaType::Movie), Some(&info("电影")));
        cache.save(false);
        cache.update(&meta("B", MediaType::Movie), Some(&info("电影")));
        let blocker = path.with_extension("json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        cache.save(false);
        assert_eq!(persisted(&path).len(), 1);
        std::fs::remove_dir(&blocker).unwrap();
        cache.save(false);
        assert_eq!(persisted(&path).len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}
