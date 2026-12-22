//! 检查点载荷的编解码（Python `app/application/search/session.py` 与 `SearchScan` 的存取部分）。
//!
//! 写出格式 3，可读格式 2 和 3；其他格式从第一页重新搜索。搜索条件是否变化、进度是否过期由使用者（#82）判断。

use mp_core::pyjson::{self, DumpOptions};
use mp_download::submission::TorrentInfo;
use mp_search::collection::{SearchCollection, SourceCursor, Targets};
use mp_torrent::pyurl::{Netloc, parse_qsl, urlsplit_raw, urlunsplit};
use serde_json::{Map, Value, json};

use crate::error::{QueueError, QueueResult};

/// 当前写出的载荷格式。
pub const CHECKPOINT_FORMAT: i64 = 3;

/// 候选里保存的字段；站点 Cookie、令牌与下载配方不在其中。
const TORRENT_FIELDS: [&str; 19] = [
    "site",
    "site_name",
    "title",
    "description",
    "media_source",
    "media_id",
    "size",
    "seeders",
    "peers",
    "grabs",
    "pubdate",
    "freedate",
    "uploadvolumefactor",
    "downloadvolumefactor",
    "hit_and_run",
    "labels",
    "pri_order",
    "category",
    "site_order",
];
/// 公开的资源编号参数。
const ID_QUERY_FIELDS: [&str; 4] = ["id", "tid", "torrentid", "torrent_id"];

fn is_public_query(key: &str) -> bool {
    let key = key.to_lowercase();
    ID_QUERY_FIELDS.contains(&key.as_str()) || matches!(key.as_str(), "https" | "type")
}

/// 可能是 passkey 或 RSS key 的路径段：含字母的长十六进制串，或字母数字混合的长串。
/// 纯数字编号和带连字符的名称不受影响。
fn is_secret_segment(segment: &str) -> bool {
    let stem = segment.split_once('.').map_or(segment, |(stem, _)| stem);
    let letters = stem.bytes().any(|b| b.is_ascii_alphabetic());
    let digits = stem.bytes().any(|b| b.is_ascii_digit());
    (letters && stem.len() >= 16 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
        || (letters
            && digits
            && stem.len() >= 24
            && stem.bytes().all(|b| b.is_ascii_alphanumeric()))
}

/// 只保留公开的定位地址；带票据或内嵌凭据的地址不保存，恢复后由站点重新生成。
///
/// 地址不合法时同样不保存（Python 抛错使整次保存失败）。
#[must_use]
pub fn public_resource_url(value: Option<&str>) -> Option<String> {
    let parts = urlsplit_raw(value.filter(|value| !value.is_empty())?).ok()?;
    let scheme = parts.scheme.as_deref()?;
    let netloc = parts.netloc.as_deref().unwrap_or("");
    let credential = Netloc(netloc);
    if !matches!(scheme, "http" | "https")
        || credential.username().is_some_and(|name| !name.is_empty())
        || credential.password().is_some_and(|word| !word.is_empty())
    {
        return None;
    }
    let query = parts.query.as_deref().unwrap_or("");
    if parse_qsl(query)
        .iter()
        .any(|(key, _)| !is_public_query(key))
        || parts.path.split('/').any(is_secret_segment)
    {
        return None;
    }
    let netloc = (!netloc.is_empty() || parts.path.is_empty() || parts.path.starts_with('/'))
        .then_some(netloc);
    Some(urlunsplit(
        Some(scheme),
        netloc,
        &parts.path,
        Some(query).filter(|query| !query.is_empty()),
        None,
    ))
}

/// 候选资源的可保存部分。
#[must_use]
pub fn torrent_snapshot(torrent: &TorrentInfo) -> Map<String, Value> {
    let mut values: Map<String, Value> = TORRENT_FIELDS
        .iter()
        .map(|name| {
            (
                (*name).to_owned(),
                torrent.get(name).cloned().unwrap_or_default(),
            )
        })
        .collect();
    values.insert(
        "page_url".to_owned(),
        json!(public_resource_url(torrent.page_url().as_deref())),
    );
    // 路径里的票据不一定认得出来，下载地址只有带公开编号参数时才保存。
    let enclosure = public_resource_url(torrent.enclosure().as_deref()).filter(|url| {
        url.split_once('?').is_some_and(|(_, query)| {
            parse_qsl(query)
                .iter()
                .any(|(key, _)| ID_QUERY_FIELDS.contains(&key.to_lowercase().as_str()))
        })
    });
    values.insert("enclosure".to_owned(), json!(enclosure));
    values
}

/// 按键排序的 JSON 文本；相同内容总是得到相同文本。
#[must_use]
pub fn encode(value: &Value) -> String {
    pyjson::dumps(
        value,
        &DumpOptions {
            ensure_ascii: false,
            sort_keys: true,
            ..DumpOptions::PYTHON_DEFAULT
        },
    )
}

fn cursor_snapshot(cursor: &SourceCursor) -> Value {
    json!({
        "next_page": cursor.next_page,
        "exhausted": cursor.exhausted,
        "failed": cursor.failed,
        "seen": cursor.seen,
        "closed": cursor.closed,
        "found": cursor.found,
        // Python 的初值是整数 0，写成同样的文本
        "last_request_at": if cursor.last_request_at == 0.0 { json!(0) } else { json!(cursor.last_request_at) },
        "refresh_pending": cursor.refresh_pending,
        "head_refresh": cursor.head_refresh,
        "last_page_signature": cursor.last_page_signature,
        "error": cursor.error,
        "failure_outcome": cursor.failure_outcome,
        "page_limit": cursor.page_limit,
        "matched_work": cursor.matched_work,
        "unmatched_pages": cursor.unmatched_pages,
    })
}

/// 收集状态的可保存形式。
#[must_use]
pub fn collection_snapshot(collection: &SearchCollection) -> Value {
    let sources: Map<String, Value> = collection
        .sources
        .iter()
        .map(|(key, cursor)| (key.clone(), cursor_snapshot(cursor)))
        .collect();
    json!({
        "targets": collection.targets,
        "sources": sources,
        "settled": collection.settled,
        "fallback": collection.fallback,
        "released": collection.released,
        "deferred": collection.deferred,
    })
}

fn invalid(what: &str) -> QueueError {
    QueueError::Payload(what.to_owned())
}

/// 逐字段读取一个 JSON 对象；类型不符即报错。
struct Reader<'a> {
    map: &'a Map<String, Value>,
}

impl<'a> Reader<'a> {
    fn new(value: &'a Value, what: &str) -> QueueResult<Self> {
        Ok(Self {
            map: value.as_object().ok_or_else(|| invalid(what))?,
        })
    }

    /// 缺失或为空值时为 `None`。
    fn optional<T>(
        &self,
        name: &str,
        convert: impl FnOnce(&'a Value) -> Option<T>,
    ) -> QueueResult<Option<T>> {
        match self.map.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => convert(value).map(Some).ok_or_else(|| invalid(name)),
        }
    }

    fn required<T>(
        &self,
        name: &str,
        convert: impl FnOnce(&'a Value) -> Option<T>,
    ) -> QueueResult<T> {
        self.optional(name, convert)?.ok_or_else(|| invalid(name))
    }

    fn flag(&self, name: &str) -> QueueResult<bool> {
        Ok(self.optional(name, Value::as_bool)?.unwrap_or(false))
    }

    fn text(&self, name: &str) -> QueueResult<Option<String>> {
        self.optional(name, |value| value.as_str().map(str::to_owned))
    }

    fn targets(&self, name: &str) -> QueueResult<Targets> {
        Ok(self.optional(name, targets)?.unwrap_or_default())
    }

    fn object(&self, name: &str) -> QueueResult<Map<String, Value>> {
        Ok(self
            .optional(name, |value| value.as_object().cloned())?
            .unwrap_or_default())
    }
}

fn targets(value: &Value) -> Option<Targets> {
    value
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

fn restore_cursor(value: &Value) -> QueueResult<SourceCursor> {
    let data = Reader::new(value, "sources")?;
    let next_page = data.optional("next_page", Value::as_i64)?.unwrap_or(0);
    Ok(SourceCursor {
        next_page,
        exhausted: data.flag("exhausted")?,
        failed: data.flag("failed")?,
        seen: data.targets("seen")?,
        closed: data.targets("closed")?,
        found: data.flag("found")?,
        last_request_at: data
            .optional("last_request_at", Value::as_f64)?
            .unwrap_or(0.0),
        refresh_pending: data.flag("refresh_pending")?,
        head_refresh: data.flag("head_refresh")?,
        last_page_signature: data.text("last_page_signature")?,
        error: data.text("error")?,
        failure_outcome: data.text("failure_outcome")?,
        page_limit: data.optional("page_limit", Value::as_i64)?,
        // 旧检查点没有记录是否见过该作品；已翻过页时不能断言从未命中，只按页数上限停止。
        matched_work: data
            .optional("matched_work", Value::as_bool)?
            .unwrap_or(next_page != 0),
        unmatched_pages: data
            .optional("unmatched_pages", |value| {
                u32::try_from(value.as_i64()?).ok()
            })?
            .unwrap_or(0),
    })
}

/// 恢复收集状态；旧格式缺少的字段取默认值，已废弃的字段忽略。
pub fn restore_collection(value: &Value) -> QueueResult<SearchCollection> {
    let data = Reader::new(value, "collection")?;
    let sources = data.required("sources", Value::as_object)?;
    Ok(SearchCollection {
        targets: data.required("targets", targets)?,
        sources: sources
            .iter()
            .map(|(key, value)| Ok((key.clone(), restore_cursor(value)?)))
            .collect::<QueueResult<_>>()?,
        settled: data.required("settled", targets)?,
        fallback: data.required("fallback", targets)?,
        released: data
            .object("released")?
            .iter()
            .map(|(season, episode)| Some((season.clone(), episode.as_i64()?)))
            .collect::<Option<_>>()
            .ok_or_else(|| invalid("released"))?,
        deferred: data.targets("deferred")?,
    })
}

/// 一次逐页搜索的完整进度。
///
/// 识别结果、候选、关键词等以 JSON 对象保存，含义由逐页搜索（#82）解释。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Checkpoint {
    /// 载荷格式；写出时总是 [`CHECKPOINT_FORMAT`]
    pub format: i64,
    /// 搜索条件的签名；变化时重新搜索
    pub contract: Option<String>,
    /// 媒体身份；变化时连同已提交目标一起作废
    pub media_identity: String,
    /// 来源进度与目标状态
    pub collection: SearchCollection,
    /// 候选键到识别结果
    pub identity: Map<String, Value>,
    /// 候选键到可保存的候选
    pub candidates: Map<String, Value>,
    /// 本轮已处理的候选
    pub attempted: Targets,
    /// 来源键到站点与关键词
    pub queries: Map<String, Value>,
    /// 全部关键词；旧格式没有保存时为 `None`
    pub keywords: Option<Vec<Value>>,
    /// 已用到的关键词位置
    pub keyword_index: i64,
    /// 来源键到重试时间
    pub retry: Map<String, Value>,
    /// 来源键到重试原因
    pub retry_reasons: Map<String, Value>,
    /// 候选键到原页重取的连续失败次数
    pub recovery_failures: Map<String, Value>,
    /// 本轮已提交下载的目标
    pub submitted: Targets,
    /// 是否已用各来源第一页的资源提交过一次
    pub first_pass_done: bool,
    /// 因等待过久而先跳过的来源：`[时间, 原因]`
    pub long_waits: Map<String, Value>,
    /// 暂缓的目标：`[原因, 时间]`
    pub cooldowns: Map<String, Value>,
    /// 保存时间（Unix 秒）
    pub saved_at: f64,
}

impl Checkpoint {
    /// 除保存时间外的内容；与上次相同时调用方可以跳过写入。
    #[must_use]
    pub fn body(&self) -> Value {
        json!({
            "format": CHECKPOINT_FORMAT,
            "contract": self.contract,
            "media_identity": self.media_identity,
            "collection": collection_snapshot(&self.collection),
            "identity": self.identity,
            "candidates": self.candidates,
            "attempted": self.attempted,
            "queries": self.queries,
            "keywords": self.keywords,
            "keyword_index": self.keyword_index,
            "retry": self.retry,
            "retry_reasons": self.retry_reasons,
            "recovery_failures": self.recovery_failures,
            "submitted": self.submitted,
            "first_pass_done": self.first_pass_done,
            "long_waits": self.long_waits,
            "cooldowns": self.cooldowns,
        })
    }

    /// 写入检查点的载荷文本。
    #[must_use]
    pub fn encode(&self) -> String {
        let mut body = self.body();
        body["saved_at"] = json!(self.saved_at);
        encode(&body)
    }

    /// 解析载荷；格式不认识时为 `None`，应从第一页重新搜索。
    pub fn decode(payload: &str) -> QueueResult<Option<Self>> {
        let value: Value =
            serde_json::from_str(payload).map_err(|e| QueueError::Payload(e.to_string()))?;
        let data = Reader::new(&value, "载荷不是对象")?;
        let Some(format @ (2 | CHECKPOINT_FORMAT)) = data.map.get("format").and_then(Value::as_i64)
        else {
            return Ok(None);
        };
        Ok(Some(Self {
            format,
            contract: data.text("contract")?,
            media_identity: data
                .required("media_identity", |value| value.as_str().map(str::to_owned))?,
            collection: restore_collection(data.required("collection", Some)?)?,
            identity: data.required("identity", |value| value.as_object().cloned())?,
            candidates: data.required("candidates", |value| value.as_object().cloned())?,
            attempted: data.targets("attempted")?,
            queries: data.required("queries", |value| value.as_object().cloned())?,
            keywords: data.optional("keywords", |value| value.as_array().cloned())?,
            keyword_index: data.required("keyword_index", Value::as_i64)?,
            retry: data.object("retry")?,
            retry_reasons: data.object("retry_reasons")?,
            recovery_failures: data.object("recovery_failures")?,
            submitted: data.targets("submitted")?,
            first_pass_done: data.flag("first_pass_done")?,
            long_waits: data.object("long_waits")?,
            cooldowns: data.object("cooldowns")?,
            saved_at: data.optional("saved_at", Value::as_f64)?.unwrap_or(0.0),
        }))
    }
}
