//! 搜索接口使用的入口：按标题、按媒体身份搜索，并维护「上次搜索」缓存（Python `app/chain/search/{title,media}.py`）。
//!
//! 流式入口把事件交给接收方后返回；丢弃 future 即取消，不再写入结果与用户快照。

use std::sync::Arc;

use indexmap::IndexMap;
use mp_download::NoExists;
use mp_download::batch::selection::NotExistMediaInfo;
use mp_download::records::build_media_key;
use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_meta::{MediaType, parse_metainfo};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

use crate::chain::SearchChain;
use crate::error::SearchError;
use crate::execution::{EventSink, object};
use crate::manual::PageSummaries;
use crate::plan::MediaSearchPlan;
use crate::provider::{ProviderEvent, ProviderRequest};
use crate::result::blocking;
use crate::rules::RuleSet;
use crate::state::{SearchParams, SearchState};

/// 按标题搜索；标题为空时浏览各站点首页。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TitleQuery {
    /// 搜索词
    pub title: String,
    /// 起始页
    pub page: i64,
    /// 限定的站点；空表示使用系统配置
    pub sites: Vec<i64>,
    /// 站点资源分类
    pub mtype: Option<MediaType>,
}

impl TitleQuery {
    fn params(&self) -> SearchParams {
        SearchParams {
            keyword: Some(self.title.clone()),
            mtype: self.mtype,
            area: Some("title".to_owned()),
            sites: self.sites.clone(),
            ..SearchParams::default()
        }
    }

    fn request(&self) -> ProviderRequest<'_> {
        ProviderRequest {
            keyword: &self.title,
            sites: &self.sites,
            page: self.page,
            mtype: self.mtype,
            ..ProviderRequest::default()
        }
    }
}

/// 按媒体身份搜索。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaQuery {
    /// 媒体来源
    pub media_source: String,
    /// 来源原生标识
    pub media_id: String,
    /// 媒体类型
    pub mtype: Option<MediaType>,
    /// 搜索范围，`imdbid` 时按 `IMDb` 编号查询
    pub area: Option<String>,
    /// 限定的季
    pub season: Option<i64>,
    /// 限定的站点；空表示使用系统配置
    pub sites: Vec<i64>,
}

impl MediaQuery {
    fn params(&self) -> SearchParams {
        SearchParams {
            keyword: None,
            identity: Some((self.media_source.clone(), self.media_id.clone())),
            mtype: self.mtype,
            area: self.area.clone(),
            season: self.season,
            sites: self.sites.clone(),
        }
    }

    pub(crate) fn by_imdb_id(&self) -> bool {
        self.area.as_deref() == Some("imdbid")
    }

    fn plan(&self, media: MediaInfo) -> MediaSearchPlan {
        MediaSearchPlan {
            no_exists: missing_season(&media, self.season),
            media,
            sites: self.sites.clone(),
            by_imdb_id: self.by_imdb_id(),
            ..MediaSearchPlan::default()
        }
    }
}

/// 指定季转换为整季缺失的搜索范围。
pub(crate) fn missing_season(media: &MediaInfo, season: Option<i64>) -> Option<NoExists> {
    let season = season?;
    let (source, id) = media.identity().unzip();
    let missing = NotExistMediaInfo {
        season: Some(season),
        ..NotExistMediaInfo::default()
    };
    Some(IndexMap::from([(
        build_media_key(source.as_deref(), id.as_deref()),
        IndexMap::from([(season, missing)]),
    )]))
}

/// 生成搜索编号。
pub type SearchIds = Arc<dyn Fn() -> String + Send + Sync>;

/// 随机搜索编号（Python `uuid4().hex`）。
#[must_use]
pub fn random_search_id() -> String {
    let mut bits = u128::from(getrandom::u64().unwrap_or_default()) << 64
        | u128::from(getrandom::u64().unwrap_or_default());
    bits = bits & !(0xf << 76) | (0x4 << 76);
    bits = bits & !(0x3 << 62) | (0x2 << 62);
    format!("{bits:032x}")
}

/// 面向接口的搜索：站点搜索加缓存。
#[derive(Clone)]
pub struct SearchService {
    pub(crate) chain: SearchChain,
    pub(crate) state: SearchState,
    pub(crate) pages: PageSummaries,
    pub(crate) ids: SearchIds,
}

impl std::fmt::Debug for SearchService {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SearchService")
            .field("chain", &self.chain)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

impl SearchService {
    /// `pages` 为各次手动分页请求共用的页摘要。
    #[must_use]
    pub fn new(chain: SearchChain, state: SearchState, pages: PageSummaries) -> Self {
        Self {
            chain,
            state,
            pages,
            ids: Arc::new(random_search_id),
        }
    }

    /// 替换搜索编号的生成方式。
    #[must_use]
    pub fn with_ids(mut self, ids: SearchIds) -> Self {
        self.ids = ids;
        self
    }

    /// 搜索状态缓存。
    #[must_use]
    pub const fn state(&self) -> &SearchState {
        &self.state
    }

    /// 上次搜索的结果。
    ///
    /// # Errors
    ///
    /// 仅在后台任务异常退出时。
    pub async fn last_results(&self) -> Result<Vec<Value>, SearchError> {
        Ok(self.chain.dump(&self.state.load_results().await?))
    }

    /// 按标题搜索，不识别媒体，只按默认规则组过滤；没有结果时保留上次的结果缓存。
    ///
    /// # Errors
    ///
    /// 站点目录或系统配置不可用。
    pub async fn search_title(
        &self,
        query: &TitleQuery,
        user_id: Option<i64>,
    ) -> Result<Vec<Value>, SearchError> {
        let params = query.params();
        self.state.save_params(&params).await?;
        log_title(query);
        let torrents = self
            .chain
            .search_all_sites(query.request(), &mut |_| {})
            .await?;
        let contexts = if torrents.is_empty() {
            tracing::warn!("{} 未搜索到资源", query.title);
            Vec::new()
        } else {
            let rules = self.title_rules().await?;
            let contexts = self.chain.title_contexts(torrents, &rules).await?;
            if contexts.is_empty() {
                tracing::warn!("{} 没有符合过滤规则的资源", query.title);
            } else {
                self.state.save_results(contexts.clone()).await?;
            }
            contexts
        };
        let results = self.chain.dump(&contexts);
        self.state
            .save_context(user_id, &params, &results, Value::Null)
            .await?;
        Ok(results)
    }

    /// 按标题搜索并逐批发布过滤后的资源。
    ///
    /// # Errors
    ///
    /// 站点目录或系统配置不可用。
    pub async fn stream_title(
        &self,
        query: &TitleQuery,
        user_id: Option<i64>,
        sink: EventSink<'_>,
    ) -> Result<(), SearchError> {
        let params = query.params();
        self.state.save_params(&params).await?;
        log_title(query);
        let rules = self.title_rules().await?;
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut publish = move |event| {
            // 接收端与搜索同生共死，发送失败说明整个搜索已被丢弃。
            let _ = events.send(event);
        };
        let search = async move {
            self.chain
                .search_all_sites(query.request(), &mut publish)
                .await
        };
        let preview = async {
            let mut contexts: Vec<DownloadContext> = Vec::new();
            let mut candidates = 0;
            while let Some(ProviderEvent { mut fields, items }) = received.recv().await {
                candidates += items.len();
                let batch = self.chain.title_contexts(items, &rules).await?;
                let items = self.chain.dump(&batch);
                contexts.extend(batch);
                fields.insert("type".into(), "append".into());
                fields.insert("items".into(), items.into());
                fields.insert("total_items".into(), contexts.len().into());
                sink(fields);
            }
            Ok((contexts, candidates))
        };
        let (searched, previewed) = tokio::join!(search, preview);
        let (contexts, candidates) = previewed?;
        searched?;
        self.state.save_results(contexts.clone()).await?;
        if contexts.is_empty() {
            tracing::warn!("{} 未搜索到资源", query.title);
        }
        let results = self.chain.dump(&contexts);
        self.state
            .save_context(user_id, &params, &results, Value::Null)
            .await?;
        sink(object(json!({
            "type": "done",
            "text": format!("搜索完成，共 {} 个资源", contexts.len()),
            "items": results,
            "total_items": contexts.len(),
            "candidate_items": candidates,
        })));
        Ok(())
    }

    /// 按媒体身份搜索，精确匹配；媒体识别失败时没有结果，并保留上次的结果缓存。
    ///
    /// # Errors
    ///
    /// 站点目录、系统配置或识别服务不可用。
    pub async fn search_media(
        &self,
        query: &MediaQuery,
        user_id: Option<i64>,
    ) -> Result<Vec<Value>, SearchError> {
        let params = query.params();
        self.state.save_params(&params).await?;
        let contexts = match self.recognize(query).await? {
            Some(media) => {
                let contexts = self.chain.run(&query.plan(media)).await?.contexts;
                self.state.save_results(contexts.clone()).await?;
                contexts
            }
            None => Vec::new(),
        };
        let results = self.chain.dump(&contexts);
        self.state
            .save_context(user_id, &params, &results, Value::Null)
            .await?;
        Ok(results)
    }

    /// 按媒体身份搜索，先发布站点原始候选，再发布过滤匹配后的最终结果。
    ///
    /// # Errors
    ///
    /// 站点目录、系统配置或识别服务不可用。
    pub async fn stream_media(
        &self,
        query: &MediaQuery,
        user_id: Option<i64>,
        sink: EventSink<'_>,
    ) -> Result<(), SearchError> {
        let params = query.params();
        self.state.save_params(&params).await?;
        let Some(media) = self.recognize(query).await? else {
            sink(recognition_failed());
            return Ok(());
        };
        // 完成事件扣到缓存写完再发布，客户端收到完成后立即断开也不会丢失结果。
        let mut done = None;
        let outcome = self
            .chain
            .stream(&query.plan(media), &mut |event| {
                if event.get("type").and_then(Value::as_str) == Some("done") {
                    done = Some(event);
                } else {
                    sink(event);
                }
            })
            .await?;
        if let Some(event) = &done {
            let results = event.get("items").and_then(Value::as_array);
            self.state
                .save_context(
                    user_id,
                    &params,
                    results.map_or(&[], Vec::as_slice),
                    Value::Null,
                )
                .await?;
        }
        self.state.save_results(outcome.contexts).await?;
        if let Some(event) = done {
            sink(event);
        }
        Ok(())
    }

    async fn title_rules(&self) -> Result<TitleRules, SearchError> {
        let names = self.chain.search_rule_groups().await?;
        self.chain.title_rules(names).await
    }

    pub(crate) async fn recognize(
        &self,
        query: &MediaQuery,
    ) -> Result<Option<MediaInfo>, SearchError> {
        let identity = (query.media_source.clone(), query.media_id.clone());
        let media = self
            .chain
            .deps
            .recognizer
            .recognize_media(query.mtype, Some(identity))
            .await
            .map_err(SearchError::Recognize)?;
        if media.is_none() {
            tracing::error!(
                "{} 媒体信息识别失败！",
                build_media_key(Some(&query.media_source), Some(&query.media_id))
            );
        }
        Ok(media)
    }
}

fn recognition_failed() -> Map<String, Value> {
    object(json!({"type": "error", "success": false, "message": "媒体信息识别失败"}))
}

fn log_title(query: &TitleQuery) {
    if query.title.is_empty() {
        tracing::info!("开始浏览资源，站点：{:?} ...", query.sites);
    } else {
        tracing::info!("开始搜索资源，关键词：{} ...", query.title);
    }
}

/// 标题搜索使用的规则：一次搜索内各批资源共用同一份规则配置。
#[derive(Clone, Default)]
pub(crate) struct TitleRules(Option<Arc<(RuleSet, Vec<String>)>>);

impl SearchChain {
    /// 读取标题搜索使用的规则组。
    pub(crate) async fn title_rules(&self, names: Vec<String>) -> Result<TitleRules, SearchError> {
        if names.is_empty() {
            return Ok(TitleRules::default());
        }
        tracing::info!("标题搜索结果使用规则组 {names:?} 过滤");
        Ok(TitleRules(Some(Arc::new((self.rule_set().await?, names)))))
    }

    /// 标题搜索的结果：只按规则组过滤，解析资源自身的标题，不匹配媒体。
    pub(crate) async fn title_contexts(
        &self,
        torrents: Vec<TorrentInfo>,
        rules: &TitleRules,
    ) -> Result<Vec<DownloadContext>, SearchError> {
        if torrents.is_empty() {
            return Ok(Vec::new());
        }
        let rules = rules.clone();
        let options = self.deps.recognizer.parse_options();
        blocking(move || {
            let torrents = match rules.0.as_deref() {
                None => torrents,
                Some((rules, names)) => {
                    let kept = keep(torrents, rules, names, &options);
                    tracing::info!("标题搜索过滤完成，剩余 {} 个资源", kept.len());
                    kept
                }
            };
            torrents
                .into_iter()
                .map(|torrent| {
                    let meta = parse_metainfo(
                        &torrent.title().unwrap_or_default(),
                        torrent.description().as_deref(),
                        None,
                        &options,
                    );
                    DownloadContext {
                        meta: Some(meta),
                        torrent: Some(torrent),
                        resource_source: "search".to_owned(),
                        ..DownloadContext::default()
                    }
                })
                .collect()
        })
        .await
    }
}

/// 按规则组筛选；规则无效时不保留任何资源。
fn keep(
    torrents: Vec<TorrentInfo>,
    rules: &RuleSet,
    names: &[String],
    options: &mp_meta::ParseOptions,
) -> Vec<TorrentInfo> {
    let kept = match rules.filter(names, &torrents, None, options) {
        Ok(None) => return torrents,
        Ok(Some(kept)) => kept,
        Err(error) => {
            tracing::error!("过滤标题搜索结果出错：{error}");
            return Vec::new();
        }
    };
    let mut slots: Vec<Option<TorrentInfo>> = torrents.into_iter().map(Some).collect();
    kept.into_iter()
        .filter_map(|(at, order)| {
            let mut torrent = slots.get_mut(at)?.take()?;
            torrent.set("pri_order", order.into());
            Some(torrent)
        })
        .collect()
}
