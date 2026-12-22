//! 订阅进度：缺集重算与整理入库后的同步（Python `app/chain/subscribe/refresh.py` 的
//! `refresh_subscribe_progress` 与 `library.py`）。
//!
//! 入库同步只补写集号与缺失集数，不判断完成；完成由下一轮检查、搜索或刷新判定。写入字段都在行锁内由当前行推导。
//!
//! 与 Python 的有意差异：交付没有季号时按第 1 季处理，不写入其他季的订阅。Python 找不到第 1 季的订阅时会退回同一
//! 媒体的任意一季，把第 1 季的集号记进去，可能使该季被误判为已下载。
//!
//! `backfill_existing_episodes` 在 Python 版只供插件调用，没有移植。

use std::collections::BTreeSet;

use mp_download::batch::NoExists;
use mp_meta::MediaType;
use mp_meta::regex::Regex;
use mp_recognize::MediaInfo;
use mp_recognize::identity::{py_strip, resolve_explicit};
use mp_runtime::clock::format_local;
use serde_json::{Map, Value, json};

use crate::chain::{MediaRequest, SubscribeChain, shown};
use crate::completion::same_scope;
use crate::error::{SubscribeError, SubscribeResult};
use crate::meta::build_subscribe_meta;
use crate::metadata::flag;
use crate::missing::MissingError;
use crate::model::{SubscriptionIdentity, SubscriptionSnapshot};
use crate::priority::{
    MOVIE, TV, get_best_version_target_episodes, normalize_episode_priority,
    prepare_subscribe_progress_fields, recorded_episodes, subscribe_media_key,
};
use crate::repository;

/// 一次进度刷新的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressRefresh {
    /// 写入的字段；没有写入时为空。
    pub fields: Vec<String>,
    /// 结果说明：`updated`、`unchanged` 或没有刷新的原因。
    pub reason: &'static str,
}

impl ProgressRefresh {
    const fn skipped(reason: &'static str) -> Self {
        Self {
            fields: Vec::new(),
            reason,
        }
    }
}

/// 一次入库交付（`TransferComplete` 事件里的媒体与元数据）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Delivery {
    media_source: String,
    media_id: String,
    season: Option<i64>,
    /// 空表示电影。
    episodes: Vec<i64>,
    content_variant: Option<String>,
    source_title: String,
    title: String,
}

impl Delivery {
    /// 从事件载荷读取；没有有效身份、类型不明或电视剧没有集号时为 `None`。
    fn from_event(data: &Value) -> Option<Self> {
        let media = MediaInfo::from_dict(data["mediainfo"].as_object()?).ok()?;
        let meta = data["meta"].as_object()?;
        let (media_source, media_id) = media.identity()?;
        let text = |name: &str| {
            let value = meta.get(name).and_then(Value::as_str);
            value.filter(|text| !text.is_empty()).map(str::to_owned)
        };
        let episodes: Vec<i64> = match media.media_type()? {
            MediaType::Movie => Vec::new(),
            MediaType::Tv => {
                let listed = meta.get("episode_list").and_then(Value::as_array)?;
                let listed = listed.iter().filter_map(Value::as_i64);
                let positive: Vec<i64> = listed.filter(|episode| *episode > 0).collect();
                (!positive.is_empty()).then_some(positive)?
            }
            _ => return None,
        };
        Some(Self {
            media_source,
            media_id,
            season: meta.get("begin_season").and_then(Value::as_i64),
            episodes,
            content_variant: text("content_variant"),
            source_title: text("org_string")
                .or_else(|| text("title"))
                .unwrap_or_default(),
            title: mp_download::submission::context::media_title_year(&media),
        })
    }

    fn identity(&self, season: Option<i64>) -> SubscriptionIdentity {
        let kind = if self.episodes.is_empty() { MOVIE } else { TV };
        SubscriptionIdentity {
            media_source: self.media_source.clone(),
            media_id: self.media_id.clone(),
            media_type: Some(kind.to_owned()),
            season,
            episode_group: None,
        }
    }

    /// 带内容变体的交付（衍生单期等）只在订阅的包含规则命中时计入；正片始终计入。
    fn matches_variant(&self, subscribe: &SubscriptionSnapshot) -> bool {
        let raw = self.content_variant.as_deref().unwrap_or_default();
        let variant = py_strip(raw).to_lowercase();
        if variant.is_empty() {
            return true;
        }
        let rule = py_strip(subscribe.include.as_deref().unwrap_or_default());
        if rule.is_empty() {
            return false;
        }
        let Ok(pattern) = Regex::new(&format!("(?i){rule}")) else {
            return rule.to_lowercase().contains(&variant);
        };
        [
            format!(".{raw}."),
            raw.to_owned(),
            self.source_title.clone(),
        ]
        .iter()
        .any(|probe| !probe.is_empty() && pattern.is_match(probe))
    }
}

/// 入库集号对应的进度字段；没有新增入库事实时为空（Python `_build_library_progress_fields`）。
fn library_fields(
    subscribe: &SubscriptionSnapshot,
    episodes: &[i64],
    now: String,
) -> Map<String, Value> {
    let targets: BTreeSet<i64> = get_best_version_target_episodes(subscribe, None)
        .into_iter()
        .collect();
    let mut recorded = recorded_episodes(subscribe.note.as_ref());
    let priority = normalize_episode_priority(subscribe.episode_priority.as_ref());
    let owned = |episode: &i64| {
        let known = priority.get(&episode.to_string());
        known.is_some_and(|priority| *priority > 0)
    };
    let accepted: BTreeSet<i64> = episodes
        .iter()
        .copied()
        .filter(|episode| targets.contains(episode) && !recorded.contains(episode))
        .filter(|episode| !owned(episode))
        .collect();
    let mut fields = Map::new();
    if accepted.is_empty() {
        return fields;
    }
    let added = i64::try_from(accepted.len()).unwrap_or(i64::MAX);
    recorded.extend(accepted);
    fields.insert("note".into(), json!(recorded));
    fields.insert("last_update".into(), now.into());
    if let Some(lack) = subscribe.lack_episode.filter(|lack| *lack != 0) {
        fields.insert("lack_episode".into(), (lack - added).max(0).into());
    }
    fields
}

impl SubscribeChain {
    /// 用已解析的缺集刷新缺失集数与当前优先级，只写变化的字段。`decided` 为计算缺集时的快照，订阅范围已变时不写。
    pub(crate) async fn refresh_progress(
        &self,
        decided: &SubscriptionSnapshot,
        no_exists: Option<&NoExists>,
        touch: bool,
        scene: &str,
    ) -> SubscribeResult<ProgressRefresh> {
        if decided.media_type.as_deref() != Some(TV) {
            return Ok(ProgressRefresh::skipped("unsupported_subscribe_type"));
        }
        let touch = touch.then(|| self.service.now());
        let mut changed = Vec::new();
        let updated = self
            .write_facts(decided, "progress", |row| {
                if !same_scope(decided, row) {
                    return Map::new();
                }
                let current = row.to_dict();
                let mut fields = prepare_subscribe_progress_fields(row, no_exists, touch);
                fields.retain(|name, value| current.get(name) != Some(value));
                changed.extend(fields.keys().cloned());
                fields
            })
            .await?;
        let Some(updated) = updated.filter(|_| !changed.is_empty()) else {
            return Ok(ProgressRefresh::skipped("unchanged"));
        };
        tracing::info!(
            "订阅 {} 进度刷新：scene={scene}，lack_episode {}->{}，current_priority {}->{}",
            updated.id,
            shown(decided.lack_episode),
            shown(updated.lack_episode),
            shown(decided.current_priority),
            shown(updated.current_priority),
        );
        Ok(ProgressRefresh {
            fields: changed,
            reason: "updated",
        })
    }

    /// 重新识别并按媒体库现状刷新一条电视剧订阅的进度（Python `refresh_subscribe_progress`）。
    ///
    /// 识别失败或缺集未知时不写，原因见 [`ProgressRefresh::reason`]。
    ///
    /// # Errors
    ///
    /// 识别链出错或写入失败。
    pub async fn refresh_subscribe_progress(
        &self,
        subscribe: &SubscriptionSnapshot,
        scene: &str,
    ) -> SubscribeResult<ProgressRefresh> {
        if subscribe.media_type.as_deref() != Some(TV) {
            return Ok(ProgressRefresh::skipped("unsupported_subscribe_type"));
        }
        if flag(subscribe.best_version) {
            return self.refresh_progress(subscribe, None, false, scene).await;
        }
        let mut meta = build_subscribe_meta(subscribe, &self.media.parse_options())?;
        let identity = resolve_explicit(
            subscribe.media_source.as_deref(),
            subscribe.media_id.as_deref(),
        );
        let request = MediaRequest {
            mtype: Some(meta.media_type),
            media_source: identity.as_ref().map(|(source, _)| source.as_str()),
            media_id: identity.as_ref().map(|(_, id)| id.as_str()),
            episode_group: subscribe.episode_group.as_deref(),
        };
        let Some(media) = self.recognize(Some(&mut meta), request).await? else {
            return Ok(ProgressRefresh::skipped("recognize_failed"));
        };
        let key = subscribe_media_key(subscribe);
        match self
            .resolve_confirmed_missing(subscribe, &meta, &media, key.as_deref())
            .await
        {
            Ok((_, no_exists)) => {
                self.refresh_progress(subscribe, Some(&no_exists), false, scene)
                    .await
            }
            Err(MissingError::Subscribe(error)) => Err(error),
            Err(MissingError::Existence(mp_download::existence::ExistenceError::Unknown(
                reason,
            ))) => {
                tracing::warn!("订阅 {} 缺集未知，本轮不刷新进度：{reason}", subscribe.name);
                Ok(ProgressRefresh::skipped("resolve_missing_failed"))
            }
            Err(error) => {
                tracing::warn!(
                    "订阅 {} 媒体库查询失败，本轮不刷新进度：{error}",
                    subscribe.name
                );
                Ok(ProgressRefresh::skipped("media_query_failed"))
            }
        }
    }

    /// 整理成功后把入库的集号补写到订阅（Python `sync_library_progress_after_transfer`）；`data` 为
    /// `TransferComplete` 事件载荷。失败只记日志，下一轮检查会按媒体库重算。
    pub async fn sync_library_progress(&self, data: &Value) {
        let Some(delivery) = Delivery::from_event(data) else {
            return;
        };
        if let Err(error) = self.apply_library_progress(&delivery).await {
            tracing::warn!(
                "整理入库后同步订阅入库状态失败：{}，{error}",
                delivery.title
            );
        }
    }

    async fn apply_library_progress(&self, delivery: &Delivery) -> SubscribeResult<()> {
        let now = format_local(self.service.now());
        let mut conn = self.service.pool().acquire().await?;
        if delivery.episodes.is_empty() {
            let found = repository::get_by(&mut conn, &delivery.identity(None)).await?;
            drop(conn);
            let Some(subscribe) = found else {
                return Ok(());
            };
            return self
                .write_library_fields(&subscribe, |row| {
                    let mut fields = Map::new();
                    if !recorded_episodes(row.note.as_ref()).contains(&1) {
                        fields.insert("note".into(), json!([1]));
                        fields.insert("last_update".into(), now.into());
                    }
                    fields
                })
                .await;
        }
        let season = delivery.season.unwrap_or(1);
        let mut found = repository::get_by(&mut conn, &delivery.identity(Some(season))).await?;
        if found.is_none() && season == 1 {
            found = repository::get_by(&mut conn, &delivery.identity(None)).await?;
        }
        drop(conn);
        let Some(subscribe) = found else {
            return Ok(());
        };
        if subscribe.season.is_some_and(|own| own != season) {
            // 同一媒体的其他季不共享入库记录
            return Ok(());
        }
        if !delivery.matches_variant(&subscribe) {
            tracing::info!(
                "跳过将内容变体（{}）交付集号 {:?} 同步至正片订阅 {}",
                shown(delivery.content_variant.as_deref()),
                delivery.episodes,
                subscribe.name
            );
            return Ok(());
        }
        self.write_library_fields(&subscribe, |row| {
            library_fields(row, &delivery.episodes, now)
        })
        .await
    }

    async fn write_library_fields(
        &self,
        subscribe: &SubscriptionSnapshot,
        build: impl FnOnce(&SubscriptionSnapshot) -> Map<String, Value> + Send,
    ) -> SubscribeResult<()> {
        let mut written = false;
        let updated = self
            .write_facts(subscribe, "transfer", |row| {
                let fields = build(row);
                written = !fields.is_empty();
                fields
            })
            .await;
        match updated {
            Ok(Some(updated)) if written => tracing::info!(
                "订阅 {} 第{}季入库记录已同步：note={}，缺失 {} 集",
                updated.name,
                shown(updated.season),
                shown(updated.note.as_ref()),
                shown(updated.lack_episode)
            ),
            // 写入已提交，只是变更事件没有发出，由恢复流程补发
            Err(SubscribeError::Effect(error)) => {
                tracing::warn!("订阅 {} 变更事件待补发：{error}", subscribe.name);
            }
            Err(error) => return Err(error),
            Ok(_) => {}
        }
        Ok(())
    }
}
