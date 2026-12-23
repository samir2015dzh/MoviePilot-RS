//! 一轮签到或登录：挑出今天还要执行的站点，执行，存历史，发通知。

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt as _;
use indexmap::{IndexMap, IndexSet};
use jiff::ZonedDateTime;
use mp_message::Message;
use mp_message::message::MTYPE_SITE;
use mp_meta::regex::Regex;
use mp_plugin::{PluginContext, PluginError, PluginResult};
use mp_runtime::event::{BoxFuture, EventType};
use mp_site_access::SiteAccess;
use serde_json::{Value, json};
use tracing::{debug, error, info, warn};

use super::config::{Config, contains, is_all, key};
use super::history::{self, Action};
use super::notice::{self, Count, Row};
use super::visit::{Caller, EXPIRED, SiteResult};
use crate::Shared;
use crate::web::Site;

/// 停用插件时，已经在访问的站点最多再等多久；框架五秒后取消任务。
const GRACE: Duration = Duration::from_secs(4);

/// 命令来自哪里，结果要回到那里。
#[derive(Clone)]
pub(super) struct Asker {
    channel: Option<String>,
    source: Option<String>,
    user: Value,
}

impl Asker {
    pub(super) fn new(event: &Value) -> Self {
        let text = |key: &str| event[key].as_str().map(str::to_owned);
        Self {
            channel: text("channel"),
            source: text("source"),
            user: event["user"].clone(),
        }
    }

    pub(super) async fn reply(&self, ctx: &PluginContext, title: String) {
        let message = Message {
            channel: self.channel.clone(),
            source: self.source.clone(),
            userid: self.user.clone(),
            title: Some(title),
            ..Message::default()
        };
        ctx.notify(message).await;
    }
}

/// 一轮任务要用的东西。
pub(super) struct Round<'a> {
    pub(super) ctx: &'a PluginContext,
    pub(super) shared: &'a Shared,
    pub(super) access: Arc<SiteAccess>,
    pub(super) config: Config,
    /// 重试关键词；没有填写或写错时为空。
    pub(super) keyword: Option<&'a Regex>,
    pub(super) now: ZonedDateTime,
    /// 本轮是不是先清掉今天的记录，重新执行。
    pub(super) fresh: bool,
    pub(super) asker: Option<Asker>,
}

/// 站点标识到结果。
pub(super) type Results = IndexMap<String, SiteResult>;

/// 站点资源里的非公开站点；失败时不知道有哪些站点，这一轮不执行。
pub(super) async fn sites(access: &SiteAccess) -> PluginResult<Vec<Site>> {
    let unavailable = |cause: String| PluginError(format!("站点资源不可用：{cause}"));
    let sites = access
        .sites()
        .map_err(|cause| unavailable(cause.to_string()))?;
    let sites = sites.indexers().await;
    let sites = sites.map_err(|cause| unavailable(cause.to_string()))?;
    let sites = sites
        .into_iter()
        .filter(|site| !crate::web::truthy(&site["public"]));
    Ok(sites.map(|site| Site::new(site, access)).collect())
}

impl Round<'_> {
    /// 执行一组站点，返回选中站点今天的结果。`signed` 是本轮签到的结果，登录时直接沿用，不再访问一次。
    pub(super) async fn run(&self, action: Action, signed: &Results) -> PluginResult<Results> {
        let name = action.name();
        history::clean(self.ctx, self.now.date()).await?;
        let day = self.now.date().to_string();
        let mut today = history::Today::load(self.ctx, action, &day).await?;

        let chosen = match action {
            Action::Sign => &self.config.sign_sites,
            Action::Login => &self.config.login_sites,
        };
        let mut sites = sites(&self.access).await?;
        if !is_all(chosen) {
            sites.retain(|site| contains(chosen, &site.id));
        }
        let selected: Vec<(Value, String)> = sites
            .iter()
            .map(|site| (site.id.clone(), site.name.clone()))
            .collect();

        if today.is_empty() || self.fresh {
            info!("今日 {day} 未{name}，开始{name}已选站点");
        } else {
            sites.retain(|site| today.wants(&site.id));
            if sites.is_empty() {
                info!("今日 {day} 已{name}，无重新{name}站点，本次任务结束");
                return Ok(today.results_of(&selected));
            }
            info!("今日 {day} 已执行{name}，重试未确认登录或命中关键词的站点");
        }
        if sites.is_empty() {
            info!("没有需要{name}的站点");
            return Ok(Results::new());
        }

        info!("开始执行{name}任务 ...");
        let done = self.visit(action, &sites, signed).await;
        // 停用插件时没有轮到的站点没有结果，也不记作执行过，下次再来。
        let missed: IndexSet<String> = sites
            .iter()
            .zip(&done)
            .filter(|(_, result)| result.is_none())
            .map(|(site, _)| key(&site.id))
            .collect();
        let rows: Vec<Visited<'_>> = sites
            .iter()
            .zip(&done)
            .filter_map(|(site, result)| {
                let id = key(&site.id);
                let reused = action == Action::Login && signed.contains_key(&id);
                let result = result.as_ref()?;
                Some(Visited {
                    site,
                    id,
                    reused,
                    result,
                    hit: self.hit(result),
                })
            })
            .collect();
        if rows.is_empty() {
            error!("站点{name}任务没有执行完，下次继续");
            if let Some(asker) = &self.asker {
                asker.reply(self.ctx, format!("站点{name}任务失败！")).await;
            }
            return Ok(Results::new());
        }
        info!("站点{name}任务完成！");
        self.record(action, &rows).await?;

        let again: Vec<Value> = if self.config.retry_keyword.is_empty() {
            // 没设置重试关键词则重试已选站点
            let selected = selected.iter().map(|(id, _)| id);
            selected
                .filter(|id| !missed.contains(&key(id)))
                .cloned()
                .collect()
        } else {
            let again = rows.iter().filter(|row| row.again());
            again.map(|row| row.site.id.clone()).collect()
        };
        debug!("下次{name}重试站点 {}", json!(again));
        let executed = selected.iter().map(|(id, _)| id);
        let executed = executed.filter(|id| !missed.contains(&key(id))).cloned();
        for row in &rows {
            today
                .results
                .insert(row.id.clone(), row.result.to_history());
        }
        today.executed = executed.collect();
        today.retry.clone_from(&again);
        today.save(self.ctx, action, &day).await?;
        self.follow_up(&rows).await;

        self.report(action, &day, &rows, &again, selected.len())
            .await;
        Ok(today.results_of(&selected))
    }

    /// 逐个访问，同时最多 `queue_cnt` 个；停用插件时不再开始新的，没有结果的为 `None`。
    async fn visit(
        &self,
        action: Action,
        sites: &[Site],
        signed: &Results,
    ) -> Vec<Option<SiteResult>> {
        let mut done = vec![None; sites.len()];
        let mut waiting = Vec::new();
        for (index, site) in sites.iter().enumerate() {
            match signed.get(&key(&site.id)) {
                Some(result) if action == Action::Login => done[index] = Some(reuse(result)),
                _ => waiting.push(self.visit_one(action, index, site)),
            }
        }
        let mut visits = futures_util::stream::iter(waiting).buffer_unordered(self.config.queue);
        let late = async {
            self.ctx.stopped().await;
            tokio::time::sleep(GRACE).await;
        };
        tokio::pin!(late);
        loop {
            tokio::select! {
                biased;
                next = visits.next() => match next {
                    Some((index, result)) => done[index] = result,
                    None => break,
                },
                () = &mut late => {
                    warn!("插件已停用，正在访问的站点没有等到结果，下次再执行");
                    break;
                }
            }
        }
        done
    }

    /// 访问一个站点；停用插件时还没有开始的不访问。
    fn visit_one<'b>(
        &'b self,
        action: Action,
        index: usize,
        site: &'b Site,
    ) -> BoxFuture<'b, (usize, Option<SiteResult>)> {
        Box::pin(async move {
            // 接口可能正在给同一个站点签到。
            let lock = self.shared.visits.of(site.number().unwrap_or_default());
            let _turn = lock.lock().await;
            if self.ctx.is_stopping() {
                return (index, None);
            }
            let host = &*self.shared.host;
            let caller = Caller {
                host,
                access: &self.access,
                hour: host.now().to_zoned_datetime(self.ctx.timezone()).hour(),
            };
            let result = match action {
                Action::Sign => caller.sign(site).await,
                Action::Login => caller.login(site).await,
            };
            (index, Some(result))
        })
    }

    fn hit(&self, result: &SiteResult) -> bool {
        self.keyword
            .is_some_and(|keyword| keyword.is_match(&result.message))
    }

    /// 把这一轮的结果加进“月日”明细。
    async fn record(&self, action: Action, rows: &[Visited<'_>]) -> PluginResult<()> {
        let key = history::label(self.now.date());
        let mut records = match self.ctx.data(&key).await? {
            Some(Value::Array(records)) => records,
            Some(Value::Null) | None => Vec::new(),
            Some(record) => vec![record],
        };
        records.extend(rows.iter().map(|row| {
            json!({
                "site": row.result.name,
                "status": row.result.message,
                "site_id": row.site.id,
                "type": action.name(),
                "success": row.result.success,
                "logged_in": row.result.logged_in,
            })
        }));
        self.ctx.save_data(&key, &json!(records)).await
    }

    /// 登录状态已经确认的站点，重新开始计算自动登录次数；Cookie 失效的，触发自动登录。结果已经存好，这里出错只记日志。
    async fn follow_up(&self, rows: &[Visited<'_>]) {
        let rows = || rows.iter().filter(|row| !row.reused);
        let alive = rows().filter(|row| row.result.completed());
        let alive: Vec<i64> = alive.filter_map(|row| row.site.number()).collect();
        if let Err(cause) = self.shared.guard.recovered(&alive).await {
            error!("更新自动登录的停手记录失败：{cause}");
        }
        for row in rows() {
            if let Err(cause) = self.refresh(row).await {
                error!("触发站点 {} 自动登录失败：{cause}", row.result.name);
            }
        }
    }

    /// Cookie 失效时让站点自动更新插件登录；库里的 Cookie 已经换过时不用。
    async fn refresh(&self, row: &Visited<'_>) -> PluginResult<()> {
        let result = row.result;
        let Some(id) = row.site.number() else {
            return Ok(());
        };
        if result.logged_in || !result.message.contains(EXPIRED) {
            return Ok(());
        }
        let now = self.shared.site(id).await?;
        let now = now.and_then(|site| site.cookie).unwrap_or_default();
        if mp_config::py_strip(&now) != row.site.cookie {
            info!("站点 {} 的 Cookie 刚刚更新过，不触发自动登录", result.name);
            return Ok(());
        }
        info!("触发站点 {} 自动登录更新Cookie和Ua", result.name);
        let data = json!({"site_id": id, "action": crate::refresh::ACTION});
        self.ctx.emit(EventType::PluginAction, data);
        Ok(())
    }

    /// 发通知，并回复命令。
    async fn report(
        &self,
        action: Action,
        day: &str,
        rows: &[Visited<'_>],
        again: &[Value],
        selected: usize,
    ) {
        let name = action.name();
        let reused = |id: &str| rows.iter().any(|row| row.reused && row.id == id);
        let count = Count {
            total: selected - rows.iter().filter(|row| row.reused).count(),
            again: again.iter().filter(|id| !reused(&key(id))).count(),
        };
        let mut listed: Vec<&Visited<'_>> = rows.iter().filter(|row| !row.reused).collect();
        if listed.is_empty() {
            return;
        }
        let notices: Vec<Row<'_>> = listed
            .iter()
            .map(|row| Row {
                result: row.result,
                again: contains(again, &row.site.id),
            })
            .collect();
        if self.config.notify {
            listed.sort_by_key(|row| row.rank());
            let listed: Vec<&SiteResult> = listed.iter().map(|row| row.result).collect();
            let rich = self.config.rich_notify;
            let message = Message {
                mtype: Some(MTYPE_SITE.to_owned()),
                title: Some(format!("【站点自动{name}】")),
                text: Some(notice::plain(name, &notices, &listed, count)),
                rich_content: rich.then(|| notice::rich(day, name, &notices, count)),
                ..Message::default()
            };
            self.ctx.notify(message).await;
        }
        if let Some(asker) = &self.asker {
            asker.reply(self.ctx, format!("站点{name}完成！")).await;
        }
    }
}

/// 登录任务沿用本轮签到的结果。
fn reuse(signed: &SiteResult) -> SiteResult {
    let logged_in = signed.completed();
    SiteResult {
        message: if logged_in {
            "登录成功（签到任务已确认）".to_owned()
        } else {
            signed.message.clone()
        },
        success: logged_in,
        logged_in,
        early: false,
        name: signed.name.clone(),
    }
}

/// 一个站点本轮的结果。
struct Visited<'a> {
    site: &'a Site,
    id: String,
    /// 登录任务沿用了签到的结果，没有再访问，通知里不列。
    reused: bool,
    result: &'a SiteResult,
    /// 命中重试关键词。
    hit: bool,
}

impl Visited<'_> {
    /// 下次还要执行。
    fn again(&self) -> bool {
        self.hit || self.result.early || !self.result.completed()
    }

    /// 通知里的次序：仅登录、签到成功、已签到、失败，最后是命中关键词的。
    fn rank(&self) -> u8 {
        let result = self.result;
        if self.hit {
            4
        } else if !result.completed() {
            3
        } else if !result.success || result.message.contains("登录成功") {
            0
        } else if result.message.contains("签到成功") {
            1
        } else if result.message.contains("已签到") {
            2
        } else {
            3
        }
    }
}
