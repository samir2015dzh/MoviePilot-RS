//! 其他来源到 TMDB 的身份转换（Python `app/chain/media/projection.py`）。
//!
//! 顺序：共享关系命中则直接取 TMDB 详情；否则豆瓣条目按标题与年份匹配、`IMDb` 标识按外部标识精确匹配，成功后把
//! 关系交给 [`MediaMappingPort::share`]。其他来源在 Python 交给插件事件，没有插件时无法转换。
//! 只实现目标为 TMDB 的方向：Python 宿主的调用方都以 TMDB 为目标。

use std::sync::{Arc, LazyLock};

use mp_media::Record;
use mp_media::text::{py_str, truthy};
use mp_media::tmdb::MatchRequest;
use mp_meta::{MediaType, parse_metainfo};
use regex::Regex;
use serde_json::Value;

use crate::chain::ChainHandle;
use crate::error::ModuleError;
use crate::identity::{DOUBAN, resolve_explicit, type_from_agent};
use crate::mapping::{MappingKind, MediaMapping, MediaMappingPort, MediaMappingQuery, lax_int};

static IMDB_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(?i:tt)[0-9]+$").expect("IMDb 标识正则"));

/// 规范化后的转换输入。
#[derive(Debug)]
struct Plan {
    source: String,
    media_id: String,
    media_type: Option<MediaType>,
    season: Option<i64>,
}

impl Plan {
    /// 身份无效或 `IMDb` 标识格式不符时为 `None`。
    fn new(
        source: &str,
        media_id: &str,
        media_type: Option<MediaType>,
        season: Option<i64>,
    ) -> Option<Self> {
        let (source, mut media_id) = resolve_explicit(Some(source), Some(media_id))?;
        if source == "imdb" {
            if !IMDB_ID.is_match(&media_id) {
                return None;
            }
            media_id = media_id.to_lowercase();
        }
        Some(Self {
            source,
            media_id,
            media_type,
            season,
        })
    }

    /// 共享关系查询；电影不带季号。
    fn query(&self) -> Option<MediaMappingQuery> {
        MediaMappingQuery::new(
            &self.source,
            &self.media_id,
            self.media_type.and_then(MappingKind::from_media_type),
            self.season
                .filter(|_| self.media_type != Some(MediaType::Movie)),
        )
    }
}

/// 来源字段转成去空白的非空文本。
fn optional_text(value: Option<&Value>) -> Option<String> {
    let value = value.filter(|value| !value.is_null())?;
    let text = py_str(value);
    let text = mp_config::py_strip(&text);
    (!text.is_empty()).then(|| text.to_owned())
}

/// 详情给出了季列表但没有 `season`：季号是整剧回退附带的，未经核实。
fn season_unlisted(result: &Record, season: Option<&Value>) -> bool {
    let (Some(season), Some(Value::Array(seasons))) = (
        season.filter(|season| !season.is_null()),
        result.get("seasons"),
    ) else {
        return false;
    };
    !seasons
        .iter()
        .any(|item| item.get("season_number") == Some(season))
}

/// 从转换得到的 TMDB 详情提取关系；类型、标识无效或季号未经核实时为 `None`。
fn extract_mapping(
    plan: &Plan,
    query: &MediaMappingQuery,
    result: &Record,
) -> Option<MediaMapping> {
    let declared = result
        .get("media_type")
        .filter(|value| truthy(Some(value)))
        .map(py_str)
        .and_then(|text| MediaType::from_zh(&text).or_else(|| type_from_agent(&text)));
    let kind = MappingKind::from_media_type(declared.or(plan.media_type)?)?;
    let season = result
        .get("season")
        .filter(|season| kind == MappingKind::Tv && !season.is_null());
    if season_unlisted(result, season) {
        return None;
    }
    let season = match season {
        None => None,
        Some(season) => Some(lax_int(season)?),
    };
    MediaMapping::new(query.clone(), lax_int(result.get("id")?)?, kind, season)
}

/// 其他来源到 TMDB 的身份转换。
#[derive(Debug, Clone)]
pub struct IdentityConverter {
    chain: ChainHandle,
    port: Option<Arc<dyn MediaMappingPort>>,
}

impl IdentityConverter {
    /// 由识别链（取 TMDB 与豆瓣模块）和共享关系端口构造；没有端口时不查询也不上报。
    #[must_use]
    pub fn new(chain: impl Into<ChainHandle>, port: Option<Arc<dyn MediaMappingPort>>) -> Self {
        Self {
            chain: chain.into(),
            port,
        }
    }

    /// 把来源身份转换为 TMDB 详情（`async_convert_media_identity(target_source=TMDB, …)`）。
    ///
    /// 结果可能带 `season` 字段：共享关系或匹配确定的 TMDB 季号。
    pub async fn convert_to_tmdb(
        &self,
        media_source: &str,
        media_id: &str,
        media_type: Option<MediaType>,
        season: Option<i64>,
    ) -> Option<Record> {
        let plan = Plan::new(media_source, media_id, media_type, season)?;
        self.convert(&plan).await
    }

    /// 为非 TMDB 条目查找 TMDB 关系（`async_match_media_mapping`）；返回值与本次上报的关系一致。
    pub async fn match_mapping(&self, query: &MediaMappingQuery) -> Option<MediaMapping> {
        let plan = Plan::new(
            query.media_source(),
            query.media_id(),
            query.kind().map(MappingKind::media_type),
            query.season(),
        )?;
        let mapping_query = plan.query()?;
        let result = self.convert(&plan).await?;
        extract_mapping(&plan, &mapping_query, &result)
    }

    async fn convert(&self, plan: &Plan) -> Option<Record> {
        let mapping = self.port.as_ref().zip(plan.query());
        if let Some((port, query)) = &mapping
            && let Some(shared) = port.query(query).await
            && let Some(mut result) = self
                .tmdb_info(shared.tmdb_id(), shared.tmdb_kind().media_type())
                .await
        {
            if let Some(season) = shared.tmdb_season() {
                result.insert("season".to_owned(), Value::from(season));
            }
            return Some(result);
        }
        let result = match plan.source.as_str() {
            DOUBAN => self.douban_to_tmdb(plan).await,
            "imdb" => self.imdb_to_tmdb(plan).await,
            _ => None,
        }?;
        if let Some((port, query)) = mapping
            && let Some(relation) = extract_mapping(plan, &query, &result)
        {
            port.share(relation);
        }
        Some(result)
    }

    /// 模块的一次详情查询；异常按没有结果处理，空对象也是没有结果。
    fn isolated(
        &self,
        module: &'static str,
        method: &'static str,
        result: Result<Option<Record>, impl Into<ModuleError>>,
    ) -> Option<Record> {
        self.chain
            .current()
            .isolated(module, method, result)
            .filter(|record| !record.is_empty())
    }

    async fn tmdb_info(&self, tmdb_id: i64, media_type: MediaType) -> Option<Record> {
        let chain = self.chain.current();
        let info = chain
            .tmdb()?
            .api()
            .get_info(Some(media_type), tmdb_id, false)
            .await;
        self.isolated("TheMovieDbModule", "async_tmdb_info", info)
    }

    async fn imdb_to_tmdb(&self, plan: &Plan) -> Option<Record> {
        tracing::info!("开始使用 IMDBID：{} 匹配TMDB信息 ...", plan.media_id);
        let chain = self.chain.current();
        chain
            .tmdb()?
            .api()
            .match_by_imdb_id(Some(&plan.media_id), plan.media_type, plan.season)
            .await
            .filter(|info| !info.is_empty())
    }

    /// 豆瓣详情 → 标题、年份、类型与季号 → 按名称匹配 TMDB。
    async fn douban_to_tmdb(&self, plan: &Plan) -> Option<Record> {
        let chain = self.chain.current();
        let info = chain
            .douban()?
            .module()
            .douban_info(&plan.media_id, plan.media_type, true)
            .await;
        let info = self.isolated("DoubanModule", "async_douban_info", info)?;
        let title = optional_text(info.get("title"))?;
        let options = chain.parse_options();
        let meta = parse_metainfo(&title, None, None, options);
        let original_name = optional_text(info.get("original_title")).map_or_else(
            || meta.name(),
            |title| parse_metainfo(&title, None, None, options).name(),
        );
        let media_type = plan
            .media_type
            .or_else(|| MediaType::from_zh(info.get("media_type")?.as_str()?))
            .unwrap_or_else(|| {
                if info.get("type").and_then(Value::as_str) == Some("movie") {
                    MediaType::Movie
                } else {
                    MediaType::Tv
                }
            });
        let season = plan.season.or(meta.begin_season);
        let year = optional_text(info.get("year"));
        let mut names: Vec<String> = Vec::new();
        for name in [
            Some(original_name),
            meta.cn_name.clone(),
            meta.en_name.clone(),
        ] {
            let name = name.map(|name| mp_config::py_strip(&name).to_owned());
            if let Some(name) = name.filter(|name| !name.is_empty() && !names.contains(name)) {
                names.push(name);
            }
        }
        for name in &names {
            if let Some(mut info) = self
                .match_by_name(name, year.as_deref(), media_type, season)
                .await
            {
                // 没有季号时写入 null：覆盖详情里可能同名的字段。
                info.insert("season".to_owned(), season.map_or(Value::Null, Value::from));
                return Some(info);
            }
        }
        None
    }

    /// `async_match_tmdbinfo(name=…)`：名称匹配，列表条目没有类型信息时补查详情。
    async fn match_by_name(
        &self,
        name: &str,
        year: Option<&str>,
        media_type: MediaType,
        season: Option<i64>,
    ) -> Option<Record> {
        tracing::info!(
            "开始使用 名称：{name} 年份：{} 匹配TMDB信息 ...",
            year.unwrap_or("None")
        );
        let chain = self.chain.current();
        let api = chain.tmdb()?.api();
        let request = MatchRequest {
            year: year.map(str::to_owned),
            season_year: year.map(str::to_owned),
            season_number: season,
            ..MatchRequest::new(name, media_type)
        };
        let info = api.match_media(&request).await;
        let info = self.isolated("TheMovieDbModule", "async_match_tmdbinfo", info)?;
        if !truthy(info.get("genres"))
            && let Some(media_type) = info
                .get("media_type")
                .and_then(Value::as_str)
                .and_then(MediaType::from_zh)
            && let Some(tmdb_id) = info.get("id").and_then(Value::as_i64)
        {
            return self.tmdb_info(tmdb_id, media_type).await;
        }
        Some(info)
    }
}
