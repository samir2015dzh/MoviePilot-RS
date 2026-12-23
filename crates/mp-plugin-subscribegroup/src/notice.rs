//! 两种事件的处理：读齐材料，在行锁里决定并写回；已处理标记与历史写在同一个事务里，要么都在，要么都没有。

use std::collections::HashSet;
use std::sync::Arc;

use jiff::Timestamp;
use mp_classify::pyval::{casefold, py_strip};
use mp_download::records::build_media_key;
use mp_download::submission::context::TorrentInfo;
use mp_history::download_history;
use mp_media::text::{py_str, truthy};
use mp_meta::MediaType;
use mp_plugin::{PluginContext, PluginError, PluginResult};
use mp_recognize::identity::{TMDB, resolve_explicit, resolve_values};
use mp_runtime::clock::format_local;
use mp_search::ports::{PgSearchConfig, SearchConfig};
use mp_subscribe::{SubscriptionPatch, SubscriptionSnapshot, repository};
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tracing::{error, info, warn};

use crate::Shared;
use crate::config::{Config, Rule, category_key};
use crate::fill::{self, Downloaded, Wanted};
use crate::history;
use crate::pattern::standard;

/// 操作历史的数据键。
pub const HISTORY: &str = "history";
/// 已经按下载填充过的媒体，一项是 `类型:媒体键`。
pub const DOWNLOAD_HANDLED: &str = "history_handle";
/// 已经处理过的新增订阅事件；原插件没有这一项，会忽略它。
pub const SUBSCRIBE_HANDLED: &str = "subscribe_handle";
/// 新增订阅事件的标记最多留多少条，只用来挡住短时间内的重复投递。
const SUBSCRIBE_HANDLED_LIMIT: usize = 500;

/// 一次事件处理的材料。
pub struct Notice {
    pub shared: Arc<Shared>,
    pub ctx: PluginContext,
    pub config: Arc<Config>,
}

/// 二级分类规则里要查库才知道的部分。
#[derive(Default)]
struct Resolved {
    sites: Vec<i64>,
    filter_groups: Vec<String>,
}

fn is_tv(kind: Option<&str>) -> bool {
    kind.and_then(MediaType::from_zh) == Some(MediaType::Tv)
}

impl Notice {
    async fn marks(&self, db: &mut PgConnection, key: &str) -> PluginResult<Vec<Value>> {
        Ok(match self.ctx.data_in(db, key).await? {
            Some(Value::Array(items)) => items,
            _ => Vec::new(),
        })
    }

    async fn system(&self, key: &str) -> PluginResult<Value> {
        let config = PgSearchConfig(self.shared.pool.clone());
        config.get(key).await.map_err(PluginError::new)
    }

    /// 锁住订阅行，按当前内容决定写什么，写回并记历史；订阅已经不在时返回 `None`，没有可写的返回空。由调用方提交。
    ///
    /// 只改数据：与原插件相同，不发订阅修改事件，也不触发重新搜索。
    async fn write(
        &self,
        db: &mut PgConnection,
        id: i64,
        kind: &str,
        decide: impl FnOnce(&SubscriptionSnapshot) -> Map<String, Value> + Send,
    ) -> PluginResult<Option<(String, Map<String, Value>)>> {
        let row = repository::lock(db, id).await;
        let Some(row) = row.map_err(PluginError::new)? else {
            return Ok(None);
        };
        let update = decide(&row);
        if !update.is_empty() {
            let now = Timestamp::now();
            let patch = SubscriptionPatch::new(update.clone()).map_err(PluginError::new)?;
            repository::stage_update(db, &row, &patch, now)
                .await
                .map_err(PluginError::new)?;
            let mut items = history::list(self.ctx.data_in(db, HISTORY).await?);
            items.push(history::entry(&row.name, kind, &update, &format_local(now)));
            let items = Value::Array(items);
            self.ctx.save_data_in(db, HISTORY, &items).await?;
        }
        Ok(Some((row.name, update)))
    }

    /// 媒体的二级分类：事件里没有时识别一次。
    async fn category(&self, id: i64, media: &Value) -> PluginResult<Option<String>> {
        if let Some(category) = media.get("category").filter(|value| truthy(Some(value))) {
            return Ok(Some(py_str(category)));
        }
        let Some((source, media_id)) =
            resolve_values(media.get("media_source"), media.get("media_id"))
        else {
            error!("订阅ID:{id} 未获取到二级分类或有效媒体身份");
            return Ok(None);
        };
        let kind = media.get("type").and_then(Value::as_str);
        let Some(kind) = kind.and_then(MediaType::from_zh) else {
            error!("订阅ID:{id} 包含无法识别的媒体类型");
            return Ok(None);
        };
        let found = self.shared.categories.category(kind, &source, &media_id);
        let found = found
            .await
            .map_err(|cause| PluginError(format!("订阅ID:{id} 未获取到二级分类：{cause}")))?;
        if let Some(category) = &found {
            info!("订阅ID:{id} 二级分类:{category} 已通过媒体信息识别");
        } else {
            error!("订阅ID:{id} 未获取到二级分类");
        }
        Ok(found)
    }

    /// 站点名换成启用站点的编号，规则组只留存在的；找不到的跳过。
    async fn resolve(&self, rule: &Rule) -> PluginResult<Resolved> {
        let mut resolved = Resolved::default();
        if !rule.sites.is_empty() {
            let mut conn = self.shared.pool.acquire().await?;
            let sites = mp_site::repository::list_active(&mut conn).await;
            let sites = sites.map_err(PluginError::new)?;
            for name in &rule.sites {
                let wanted = casefold(name);
                let found = sites.iter().find(|site| casefold(&site.name) == wanted);
                match found.map(|site| site.id) {
                    Some(id) if resolved.sites.contains(&id) => {}
                    Some(id) => resolved.sites.push(id),
                    None => warn!("没有叫“{name}”的启用站点，跳过"),
                }
            }
        }
        if !rule.filter_groups.is_empty() {
            let groups = self.system("UserFilterRuleGroups").await?;
            let groups = groups.as_array().map(Vec::as_slice).unwrap_or_default();
            for name in &rule.filter_groups {
                if groups.iter().any(|group| group["name"] == name.as_str()) {
                    resolved.filter_groups.push(name.clone());
                } else {
                    warn!("没有叫“{name}”的优先级规则组，跳过");
                }
            }
        }
        Ok(resolved)
    }

    /// 添加订阅后按二级分类填充（Python `subscribe_notice`）。
    pub async fn subscribed(&self, event: &Value) -> PluginResult<()> {
        if !self.config.category || self.config.rules.is_empty() {
            return Ok(());
        }
        let id = event.get("subscribe_id");
        let id = id.and_then(|id| id.as_i64().or_else(|| id.as_str()?.trim().parse().ok()));
        let media = event.get("mediainfo").filter(|media| truthy(Some(media)));
        let (Some(id), Some(media)) = (id.filter(|id| *id != 0), media) else {
            error!("订阅事件数据不完整");
            return Ok(());
        };
        let key = event.get("idempotency_key").and_then(Value::as_str);
        let key = key
            .filter(|key| !key.is_empty())
            .map_or_else(|| format!("subscribe:{id}"), str::to_owned);
        let handled = |marks: &[Value]| marks.iter().any(|mark| *mark == key.as_str());
        let mut conn = self.shared.pool.acquire().await?;
        let marks = self.marks(&mut conn, SUBSCRIBE_HANDLED).await?;
        drop(conn);
        if handled(&marks) {
            info!("订阅ID:{id} 的新增事件已处理过，不再重复处理");
            return Ok(());
        }
        // 可能要联网识别，放在排队之前。
        let Some(category) = self.category(id, media).await? else {
            return Ok(());
        };
        let Some(rule) = self.config.rules.get(&category_key(&category)) else {
            info!("订阅ID:{id} 二级分类:{category} 未配置自定义规则");
            return Ok(());
        };
        let _writing = self.shared.writing.lock().await;
        let resolved = self.resolve(rule).await?;
        let tv = self.system("DefaultTvSubscribeConfig").await?;
        let movie = self.system("DefaultMovieSubscribeConfig").await?;
        let mut tx = self.shared.pool.begin().await?;
        let mut marks = self.marks(&mut tx, SUBSCRIBE_HANDLED).await?;
        if handled(&marks) {
            return Ok(());
        }
        let kind = format!("二级分类自定义配置 {category}");
        let written = self.write(&mut tx, id, &kind, |row| {
            let defaults = if is_tv(row.media_type.as_deref()) {
                &tv
            } else {
                &movie
            };
            fill::from_category(row, wanted(rule, &resolved, row), defaults, media)
        });
        let Some((name, update)) = written.await? else {
            error!("订阅ID:{id} 对应订阅记录不存在");
            return Ok(());
        };
        marks.push(Value::from(key.as_str()));
        let extra = marks.len().saturating_sub(SUBSCRIBE_HANDLED_LIMIT);
        marks.drain(..extra);
        let marks = Value::Array(marks);
        self.ctx
            .save_data_in(&mut tx, SUBSCRIBE_HANDLED, &marks)
            .await?;
        tx.commit().await?;
        if update.is_empty() {
            info!("订阅记录:{name} 二级分类:{category} 无需填充");
        } else {
            info!(
                "订阅记录:{name} 二级分类:{category} 填充成功 {}",
                json!(update)
            );
        }
        Ok(())
    }

    /// 添加下载后填充订阅里空着的字段（Python `download_notice`）。
    pub async fn downloaded(&self, event: &Value) -> PluginResult<()> {
        if !self.config.enabled || !self.config.fills_anything() {
            return Ok(());
        }
        let hash = event
            .get("hash")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let context = event.get("context").filter(|context| truthy(Some(context)));
        let (false, Some(context)) = (hash.is_empty(), context) else {
            error!("下载事件数据不完整");
            return Ok(());
        };
        let mut conn = self.shared.pool.acquire().await?;
        let record = download_history::get_by_hash(&mut conn, hash).await;
        drop(conn);
        let Some(record) = record.map_err(PluginError::new)? else {
            warn!("种子hash:{hash} 对应下载记录不存在");
            return Ok(());
        };
        let title = &record.title;
        let identity = resolve_explicit(record.media_source.as_deref(), record.media_id.as_deref());
        let Some((source, media_id)) = identity else {
            warn!("下载历史:{title} 缺少有效媒体身份");
            return Ok(());
        };
        if !is_tv(Some(&record.media_type)) {
            info!("下载历史:{title} 不是电视剧，不进行官组填充");
            return Ok(());
        }
        let media_key = build_media_key(Some(&source), Some(&media_id));
        let handle_key = format!("{}:{media_key}", record.media_type);
        // 原插件 2.x 只记 TMDB 编号。
        let old_key = (source == TMDB).then(|| format!("{}:{media_id}", record.media_type));
        let season = record.seasons.as_deref().and_then(single_season);

        let torrent = context.get("torrent_info").and_then(Value::as_object);
        let site = torrent.and_then(|torrent| torrent.get("site"));
        let site = site.filter(|site| truthy(Some(site)));
        let downloaded = Downloaded {
            meta: context.get("meta_info"),
            site: site.filter(|_| self.config.fills("站点")),
            torrent: torrent
                .map(|torrent| {
                    mp_search::rules::torrent_snapshot(&TorrentInfo::from_dict(torrent), None)
                })
                .unwrap_or_default(),
        };
        let downloaded = self.in_scope(downloaded).await?;

        let _writing = self.shared.writing.lock().await;
        let mut tx = self.shared.pool.begin().await?;
        let mut marks = self.marks(&mut tx, DOWNLOAD_HANDLED).await?;
        let known = |key: &str| marks.iter().any(|mark| *mark == key);
        if known(&handle_key) || old_key.as_deref().is_some_and(known) {
            info!("下载历史:{title} 已处理过，不再重复处理");
            return Ok(());
        }
        let rows = repository::list_by_media_identity(&mut tx, &source, &media_id).await;
        let mut rows = rows.map_err(PluginError::new)?;
        rows.retain(|row| season.is_none() || row.season == season);
        if rows.is_empty() {
            info!("下载历史:{title} {media_key} 对应订阅记录不存在");
            return Ok(());
        }
        let mut filled = Vec::new();
        for row in rows {
            if !is_tv(row.media_type.as_deref()) {
                info!("订阅记录:{} 不是电视剧，不进行官组填充", row.name);
                continue;
            }
            let written = self.write(&mut tx, row.id, "种子下载自定义配置", |row| {
                fill::from_download(row, &self.config, &downloaded)
            });
            match written.await? {
                None => info!("订阅记录:{} 已经不在，跳过", row.name),
                Some((name, update)) if update.is_empty() => {
                    info!("订阅记录:{name} 无需填充");
                }
                Some(done) => filled.push(done),
            }
        }
        if filled.is_empty() {
            return Ok(());
        }
        marks.push(Value::from(handle_key));
        let marks = Value::Array(marks);
        self.ctx
            .save_data_in(&mut tx, DOWNLOAD_HANDLED, &marks)
            .await?;
        tx.commit().await?;
        for (name, update) in filled {
            info!("订阅记录:{name} 填充成功 {}", json!(update));
        }
        Ok(())
    }

    /// 站点不在订阅站点范围内时不填站点。
    async fn in_scope<'a>(&self, mut downloaded: Downloaded<'a>) -> PluginResult<Downloaded<'a>> {
        if let Some(site) = downloaded.site {
            let scope = self.system("RssSites").await?;
            let scope: HashSet<String> =
                scope.as_array().into_iter().flatten().map(py_str).collect();
            if !scope.contains(&py_str(site)) {
                downloaded.site = None;
            }
        }
        Ok(downloaded)
    }
}

/// 下载历史里只有一季时的季号（`S01`）。
fn single_season(seasons: &str) -> Option<i64> {
    let digits = seasons.strip_prefix('S')?;
    let number = !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit());
    number.then(|| digits.parse().ok()).flatten()
}

/// 这条规则要写的字段，次序同原插件。
fn wanted(rule: &Rule, resolved: &Resolved, row: &SubscriptionSnapshot) -> Wanted {
    let text = |field: &'static str| {
        let value = rule.text(field)?;
        Some((field, Value::from(standard(field, value))))
    };
    let list = |field, value: Value| truthy(Some(&value)).then_some((field, value));
    let save_path = rule.text("save_path").map(|path| {
        let year = row.year.as_deref().filter(|year| !year.is_empty());
        let name = match year {
            Some(year) => format!("{} ({year})", row.name),
            None => py_strip(&row.name).to_owned(),
        };
        ("save_path", Value::from(path.replace("{name}", &name)))
    });
    [
        text("include"),
        text("exclude"),
        list("sites", json!(resolved.sites)),
        list("filter_groups", json!(resolved.filter_groups)),
        text("resolution"),
        text("quality"),
        text("effect"),
        save_path,
    ]
    .into_iter()
    .flatten()
    .collect()
}

#[cfg(test)]
mod tests {
    use super::single_season;

    #[test]
    fn only_a_single_season_narrows() {
        for (text, wanted) in [
            ("S01", Some(1)),
            ("S0", Some(0)),
            ("S12", Some(12)),
            ("S01-S02", None),
            ("S01E02", None),
            ("s01", None),
            ("S", None),
            ("", None),
        ] {
            assert_eq!(single_season(text), wanted, "{text}");
        }
    }
}
