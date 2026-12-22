//! 媒体资源搜索的状态机（Python `app/chain/search/execution.py`）：准备、换词、过滤匹配与提前停止。

use std::sync::Arc;

use mp_download::submission::{DownloadContext, TorrentInfo};
use mp_recognize::MediaInfo;
use serde_json::{Map, Value, json};

use crate::chain::SearchChain;
use crate::error::SearchError;
use crate::matching::SeasonEpisodes;
use crate::plan::{
    MediaSearchPlan, keywords, needs_media_details, prepare_media_input, season_episodes, text,
};
use crate::provider::ProviderRequest;
use crate::result::{Counts, ResultRequest, blocking, candidate_context};

/// 搜索的最终结果与各阶段诊断。
#[derive(Debug, Clone, Default)]
pub struct SearchResolution {
    /// 最终保留的资源
    pub contexts: Vec<DownloadContext>,
    /// 站点返回的原始候选总数
    pub candidate_count: usize,
    /// 各筛选阶段的计数
    pub counts: Counts,
    /// 目标媒体识别失败，没有搜索
    pub recognition_failed: bool,
}

/// 流式事件接收方；事件为可直接序列化的 JSON 对象。
pub type EventSink<'a> = &'a mut (dyn FnMut(Map<String, Value>) + Send);

/// JSON 对象字面量的内容。
pub(crate) fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn reborrow<'a>(sink: &'a mut Option<EventSink<'_>>) -> Option<EventSink<'a>> {
    match sink {
        Some(sink) => Some(&mut **sink),
        None => None,
    }
}

/// 换词前随机等待 1 到 10 秒。
fn keyword_delay() -> u64 {
    u64::from(getrandom::u32().unwrap_or(4) % 10) + 1
}

impl SearchChain {
    /// 执行一次媒体搜索，只返回最终结果。
    ///
    /// # Errors
    ///
    /// 站点目录、系统配置或识别服务不可用，或订阅搜索已取消。
    pub async fn run(&self, plan: &MediaSearchPlan) -> Result<SearchResolution, SearchError> {
        self.resolve(plan, None).await
    }

    /// 执行一次媒体搜索并发布进度、候选预览与最终结果；出错或被取消时不会发布完成事件。
    ///
    /// # Errors
    ///
    /// 与 [`Self::run`] 相同。
    pub async fn stream(
        &self,
        plan: &MediaSearchPlan,
        sink: EventSink<'_>,
    ) -> Result<SearchResolution, SearchError> {
        let outcome = self.resolve(plan, Some(&mut *sink)).await?;
        if outcome.recognition_failed {
            sink(object(json!({
                "type": "error",
                "success": false,
                "message": "媒体信息识别失败",
            })));
            return Ok(outcome);
        }
        let total = outcome.contexts.len();
        let summary = object(json!({
            "items": self.dump(&outcome.contexts),
            "total_items": total,
            "candidate_items": outcome.candidate_count,
            "match_counts": outcome.counts,
        }));
        for (kind, stage, text) in [
            (
                "replace",
                "filtered",
                format!("过滤匹配完成，共 {total} 个资源"),
            ),
            ("done", "done", format!("搜索完成，共 {total} 个资源")),
        ] {
            let mut event = summary.clone();
            event.insert("type".into(), kind.into());
            event.insert("stage".into(), stage.into());
            if kind == "replace" {
                event.insert("value".into(), 100.into());
            }
            event.insert("text".into(), text.into());
            sink(event);
        }
        Ok(outcome)
    }

    /// 接口输出的资源（`Context.to_dict()`）。
    pub(crate) fn dump(&self, contexts: &[DownloadContext]) -> Vec<Value> {
        let now = self.deps.clock.now();
        let tz = self.deps.clock.tz();
        contexts
            .iter()
            .map(|context| Value::Object(context.to_dict(now, &tz)))
            .collect()
    }

    /// 规范化目标媒体并补全详情；识别失败时为 `None`。
    async fn prepare(&self, plan: &MediaSearchPlan) -> Result<Option<MediaInfo>, SearchError> {
        let recognizer = &*self.deps.recognizer;
        let mut media = plan.media.clone();
        let options = recognizer.parse_options();
        media = blocking(move || {
            prepare_media_input(&mut media, &options);
            media
        })
        .await?;
        tracing::info!(
            "开始搜索资源，关键词：{} ...",
            plan.keyword
                .clone()
                .filter(|keyword| !keyword.is_empty())
                .or_else(|| text(&media, "title"))
                .unwrap_or_default()
        );
        if needs_media_details(&media) {
            let found = recognizer
                .recognize_media(media.media_type(), media.identity())
                .await
                .map_err(SearchError::Recognize)?;
            let Some(found) = found else {
                return Ok(None);
            };
            media = found;
        }
        let supplemented = recognizer
            .supplement(&media)
            .await
            .map_err(SearchError::Recognize)?;
        Ok(Some(supplemented.unwrap_or(media)))
    }

    async fn resolve(
        &self,
        plan: &MediaSearchPlan,
        mut sink: Option<EventSink<'_>>,
    ) -> Result<SearchResolution, SearchError> {
        let Some(media) = self.prepare(plan).await? else {
            tracing::error!("媒体信息识别失败！");
            return Ok(SearchResolution {
                recognition_failed: true,
                ..SearchResolution::default()
            });
        };
        let settings = (self.deps.settings)();
        let seasons = season_episodes(&media, plan.no_exists.as_ref());
        let mut keywords = keywords(&media, plan.keyword.as_deref(), settings.max_name_limit);
        if self.budget.is_some() && plan.by_imdb_id && text(&media, "imdb_id").is_some() {
            // 按编号查询时各别名都是同一个请求，订阅搜索只执行一轮。
            keywords.truncate(1);
        }

        let previous = self
            .activity
            .as_ref()
            .map_or(0, |activity| activity.discovered());
        let mut torrents: Vec<TorrentInfo> = Vec::new();
        let mut outcome = SearchResolution::default();
        let mut parsed = false;
        for (round, keyword) in keywords.iter().enumerate() {
            if round > 0 && self.budget.is_none() {
                self.deps.sleeper.sleep(keyword_delay()).await;
            }
            let request = ProviderRequest {
                keyword,
                media: Some(&media),
                sites: &plan.sites,
                by_imdb_id: plan.by_imdb_id,
                ..ProviderRequest::default()
            };
            let batch = self
                .search_keyword(request, torrents.len(), reborrow(&mut sink))
                .await?;
            if batch.is_empty() {
                continue;
            }
            torrents.extend(batch);
            if let Some(activity) = &self.activity {
                activity
                    .set_discovered(previous + i64::try_from(torrents.len()).unwrap_or(i64::MAX));
            }
            self.parse(
                plan,
                &media,
                seasons.as_ref(),
                &torrents,
                &mut outcome,
                reborrow(&mut sink),
            )
            .await?;
            parsed = true;
            let confirmed = outcome
                .contexts
                .iter()
                .any(|context| matches!(context.match_status.as_deref(), None | Some("exact")));
            if confirmed && !settings.multiple_name {
                tracing::info!("共搜索到 {} 个可用资源，停止搜索", outcome.contexts.len());
                break;
            }
        }
        if !parsed {
            self.parse(
                plan,
                &media,
                seasons.as_ref(),
                &torrents,
                &mut outcome,
                sink,
            )
            .await?;
        }
        outcome.candidate_count = torrents.len();
        tracing::info!(
            "搜索返回 {} 个候选，保留 {} 个，过滤匹配统计：{:?}",
            outcome.candidate_count,
            outcome.contexts.len(),
            outcome.counts
        );
        Ok(outcome)
    }

    /// 重新过滤匹配全部累计候选；计数只描述当前候选，不重复叠加。
    async fn parse(
        &self,
        plan: &MediaSearchPlan,
        media: &MediaInfo,
        seasons: Option<&SeasonEpisodes>,
        torrents: &[TorrentInfo],
        outcome: &mut SearchResolution,
        sink: Option<EventSink<'_>>,
    ) -> Result<(), SearchError> {
        if let Some(sink) = sink {
            sink(object(json!({
                "type": "progress",
                "stage": "filtering",
                "value": 98,
                "text": format!("正在过滤匹配 {} 个候选资源 ...", torrents.len()),
            })));
        }
        outcome.counts.clear();
        outcome.contexts = self
            .parse_result(
                torrents,
                ResultRequest {
                    media,
                    keyword: plan.keyword.as_deref(),
                    rule_groups: plan.rule_groups.as_deref(),
                    season_episodes: seasons,
                    custom_words: &plan.custom_words,
                    filter_params: &plan.filter_params,
                    candidate_filter: plan.candidate_filter.as_ref(),
                },
                &mut outcome.counts,
            )
            .await?;
        Ok(())
    }

    /// 搜索一个关键词；流式搜索逐页发布候选预览，`found` 为此前累计的候选数。
    async fn search_keyword(
        &self,
        request: ProviderRequest<'_>,
        found: usize,
        sink: Option<EventSink<'_>>,
    ) -> Result<Vec<TorrentInfo>, SearchError> {
        let Some(sink) = sink else {
            return self.search_all_sites(request, &mut |_| {}).await;
        };
        let options = self.deps.recognizer.parse_options();
        let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
        let mut publish = move |event| {
            // 接收端与搜索同生共死，发送失败说明整个搜索已被丢弃。
            let _ = events.send(event);
        };
        let search = async move { self.search_all_sites(request, &mut publish).await };
        let preview = async {
            let mut total = found;
            while let Some(event) = received.recv().await {
                let crate::provider::ProviderEvent { mut fields, items } = event;
                total += items.len();
                let options = Arc::clone(&options);
                let contexts = blocking(move || {
                    items
                        .iter()
                        .map(|torrent| candidate_context(torrent, &options))
                        .collect::<Vec<_>>()
                })
                .await?;
                fields.insert("type".into(), "append".into());
                fields.insert("stage".into(), "searching".into());
                fields.insert("items".into(), Value::Array(self.dump(&contexts)));
                fields.insert("total_items".into(), total.into());
                fields.insert("candidate_items".into(), total.into());
                sink(fields);
            }
            Ok(())
        };
        let (results, previewed) = tokio::join!(search, preview);
        previewed?;
        results
    }
}
