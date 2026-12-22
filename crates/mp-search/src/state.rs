//! 搜索参数与结果的缓存（Python `app/application/search/state.py` 与 `ChainBase` 的文件缓存）。
//!
//! 参数与结果是全局的「上次搜索」，分两次写入，并发搜索各自以最后写入的为准；每个用户的上下文是一份完整快照，
//! 一次写入。读写失败只记日志，不影响搜索。Python 的缓存是 pickle，两版互不可读，读不懂的内容按没有缓存处理。

use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_media::text::{py_str, truthy};
use mp_meta::MediaType;
use mp_recognize::MediaInfo;
use mp_recognize::identity::{normalize_source, py_strip, resolve_values};
use mp_torrent::TorrentFileCache;
use serde_json::{Map, Value, json};

use crate::error::SearchError;
use crate::result::blocking;

const PARAMS_KEY: &str = "__search_params__";
const RESULT_KEY: &str = "__search_result__";

/// 一次搜索的公开参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SearchParams {
    /// 搜索词
    pub keyword: Option<String>,
    /// 媒体来源与原生标识
    pub identity: Option<(String, String)>,
    /// 媒体类型
    pub mtype: Option<MediaType>,
    /// 搜索范围，`title` 或 `imdbid`
    pub area: Option<String>,
    /// 季号
    pub season: Option<i64>,
    /// 站点
    pub sites: Vec<i64>,
}

impl SearchParams {
    /// 前端重新搜索使用的稳定字段；既没有搜索词也没有媒体身份时为 `None`。
    #[must_use]
    pub fn build(&self) -> Option<Map<String, Value>> {
        let sites: Vec<String> = self.sites.iter().map(ToString::to_string).collect();
        let (source, id) = self
            .identity
            .as_ref()
            .map_or((None, None), |(source, id)| (Some(source), Some(id)));
        normalize_params(&json!({
            "keyword": self.keyword,
            "media_source": source,
            "media_id": id,
            "type": self.mtype.map(MediaType::as_str),
            "area": self.area,
            "season": self.season,
            "sites": sites.join(","),
        }))
    }
}

/// 带来源前缀的媒体键，如 `tmdb:123`。
fn parse_media_key(text: &str) -> Option<(String, String)> {
    let (prefix, id) = text.split_once(':')?;
    let id = py_strip(id);
    (!id.is_empty() && id != "0")
        .then(|| normalize_source(prefix))
        .flatten()
        .map(|source| (source, id.to_owned()))
}

/// 把参数归一为稳定字段；没有显式身份时，形如 `tmdb:123` 的搜索词按媒体身份处理。
#[must_use]
pub fn normalize_params(params: &Value) -> Option<Map<String, Value>> {
    let params = params.as_object()?;
    let text = |name: &str| {
        params
            .get(name)
            .filter(|value| truthy(Some(value)))
            .map(py_str)
            .unwrap_or_default()
    };
    let mut keyword = text("keyword");
    let mut identity = resolve_values(params.get("media_source"), params.get("media_id"));
    if identity.is_none() {
        identity = parse_media_key(&keyword);
        if identity.is_some() {
            keyword.clear();
        }
    }
    if keyword.is_empty() && identity.is_none() {
        return None;
    }
    let (source, id) = identity.unwrap_or_default();
    let season = params
        .get("season")
        .filter(|season| !season.is_null())
        .map(py_str)
        .unwrap_or_default();
    let result_type = Some(text("result_type"))
        .filter(|kind| !kind.is_empty())
        .unwrap_or_else(|| "torrent".to_owned());
    Some(
        [
            ("keyword", keyword),
            ("media_source", source),
            ("media_id", id),
            ("type", text("type")),
            ("area", text("area")),
            ("title", text("title")),
            ("year", text("year")),
            ("season", season),
            ("episode", text("episode")),
            ("sites", text("sites")),
            ("result_type", result_type),
        ]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), Value::String(value)))
        .collect(),
    )
}

fn encode(context: &DownloadContext) -> Result<Value, serde_json::Error> {
    Ok(json!({
        "meta_info": serde_json::to_value(&context.meta)?,
        "media_info": context.media.as_ref().map(MediaInfo::fields),
        "torrent_info": context.torrent.as_ref().map(TorrentInfo::fields),
        "resource_source": context.resource_source,
        "match_source": context.match_source,
        "candidate_recognized": context.candidate_recognized,
        "media_info_is_target": context.media_info_is_target,
        "match_status": context.match_status,
        "match_reason": context.match_reason,
    }))
}

fn decode(value: &Value) -> Result<DownloadContext, String> {
    let text = |name: &str| value[name].as_str().map(str::to_owned);
    let flag = |name: &str| value[name].as_bool().unwrap_or(false);
    let unknown = || "unknown".to_owned();
    Ok(DownloadContext {
        meta: serde_json::from_value(value["meta_info"].clone()).map_err(|e| e.to_string())?,
        media: value["media_info"]
            .as_object()
            .map(MediaInfo::from_dict)
            .transpose()
            .map_err(|e| e.to_string())?,
        torrent: value["torrent_info"]
            .as_object()
            .map(TorrentInfo::from_dict),
        resource_source: text("resource_source").unwrap_or_else(unknown),
        match_source: text("match_source").unwrap_or_else(unknown),
        candidate_recognized: flag("candidate_recognized"),
        media_info_is_target: flag("media_info_is_target"),
        match_status: text("match_status"),
        match_reason: text("match_reason"),
        ..DownloadContext::default()
    })
}

fn context_key(user_id: i64) -> String {
    format!("{PARAMS_KEY}_context_{user_id}")
}

/// 搜索状态的读写。
#[derive(Debug, Clone)]
pub struct SearchState(TorrentFileCache);

impl SearchState {
    /// 使用部署的文件缓存。
    #[must_use]
    pub const fn new(cache: TorrentFileCache) -> Self {
        Self(cache)
    }

    async fn save(
        &self,
        key: String,
        content: impl FnOnce() -> Result<Vec<u8>, serde_json::Error> + Send + 'static,
    ) -> Result<(), SearchError> {
        let cache = self.0.clone();
        blocking(move || {
            let saved = content()
                .map_err(std::io::Error::from)
                .and_then(|content| cache.set(&key, &content));
            if let Err(error) = saved {
                tracing::error!("保存缓存 {key} 出错：{error}");
            }
        })
        .await
    }

    async fn load<T: Send + 'static>(
        &self,
        key: String,
        parse: impl FnOnce(&Value) -> Result<T, String> + Send + 'static,
    ) -> Result<Option<T>, SearchError> {
        let cache = self.0.clone();
        blocking(move || {
            let content = match cache.get(&key) {
                Ok(content) => content.filter(|content| !content.is_empty())?,
                Err(error) => {
                    tracing::error!("加载缓存 {key} 出错：{error}");
                    return None;
                }
            };
            serde_json::from_slice(&content)
                .map_err(|error| error.to_string())
                .and_then(|value| parse(&value))
                .inspect_err(|error| tracing::error!("加载缓存 {key} 出错：{error}"))
                .ok()
        })
        .await
    }

    /// 保存最后一次有效的搜索参数；没有搜索词和媒体身份的参数不保存。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。写入失败只记日志。
    pub async fn save_params(&self, params: &SearchParams) -> Result<(), SearchError> {
        match params.build() {
            Some(params) => {
                self.save(PARAMS_KEY.to_owned(), move || serde_json::to_vec(&params))
                    .await
            }
            None => Ok(()),
        }
    }

    /// 最后一次搜索的参数。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。
    pub async fn load_params(&self) -> Result<Option<Map<String, Value>>, SearchError> {
        let params = self
            .load(PARAMS_KEY.to_owned(), |value| Ok(normalize_params(value)))
            .await?;
        Ok(params.flatten())
    }

    /// 保存最后一次搜索的结果。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。写入失败只记日志。
    pub async fn save_results(&self, contexts: Vec<DownloadContext>) -> Result<(), SearchError> {
        self.save(RESULT_KEY.to_owned(), move || {
            let items: Vec<Value> = contexts.iter().map(encode).collect::<Result<_, _>>()?;
            serde_json::to_vec(&items)
        })
        .await
    }

    /// 最后一次搜索的结果；没有搜索过时为空。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。
    pub async fn load_results(&self) -> Result<Vec<DownloadContext>, SearchError> {
        let results = self
            .load(RESULT_KEY.to_owned(), |value| {
                value
                    .as_array()
                    .ok_or("搜索结果不是列表")?
                    .iter()
                    .map(decode)
                    .collect::<Result<Vec<_>, _>>()
            })
            .await?;
        Ok(results.unwrap_or_default())
    }

    /// 一次写入用户的参数、结果与诊断，避免并发搜索交叉拼接；没有用户身份时不保存。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。写入失败只记日志。
    pub async fn save_context(
        &self,
        user_id: Option<i64>,
        params: &SearchParams,
        results: &[Value],
        diagnostics: Value,
    ) -> Result<(), SearchError> {
        let Some(user_id) = user_id else {
            return Ok(());
        };
        let context = json!({
            "params": params.build().unwrap_or_default(),
            "results": results,
            "diagnostics": diagnostics,
        });
        self.save(context_key(user_id), move || serde_json::to_vec(&context))
            .await
    }

    /// 用户最近完成的搜索快照：`params`、`results`（`Context.to_dict()`）与 `diagnostics`。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。
    pub async fn load_context(
        &self,
        user_id: Option<i64>,
    ) -> Result<Option<Map<String, Value>>, SearchError> {
        let Some(user_id) = user_id else {
            return Ok(None);
        };
        let context = self
            .load(context_key(user_id), |value| Ok(value.as_object().cloned()))
            .await?;
        Ok(context.flatten())
    }
}
