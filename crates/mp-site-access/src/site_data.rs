//! 站点数据刷新与站点更新后的后续处理（工单 #68；Python `app/chain/site.py` 的 `refresh_userdata(s)`、
//! `_post_site_messages`、`cache_site_icon`、`clear_site_data` 与 `cache_site_userdata`）。

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use mp_site::domain::{host_label, site_domain};
use mp_site::{SiteError, repository};
use mp_torrent::pyurl::{same_origin, urljoin};
use mp_torrent::transport::BoxFuture;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::http::{RedirectPolicy, SiteRequest, open_get, url_origin_for_log};
use crate::module::SiteAccess;
use crate::time::now;
use crate::userdata::{UserData, icon_link};
use crate::value::{int_or_zero, py_str, site_name, text_or_empty, truthy};

/// 站点消息的通知类型（Python `MessageType.SiteMessage`）。
pub const SITE_MESSAGE_TYPE: &str = "站点";

/// 站点通知。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteMessage {
    /// 标题
    pub title: String,
    /// 正文
    pub text: Option<String>,
    /// 链接
    pub link: Option<String>,
    /// 来源标识；同一来源只通知一次
    pub source: Option<String>,
}

/// 刷新结果的去向。
pub trait SiteNotifier: Send + Sync {
    /// 发布 `SiteRefreshed`；全部站点刷新后 ID 为 `*`。
    fn site_refreshed(&self, site_id: Value);
    /// 发送站点通知（Python `post_message`）。
    fn post_message(&self, message: SiteMessage) -> BoxFuture<'_, ()>;
}

/// 批量刷新的宿主：停止标志与任务进度。
pub trait RefreshHost: Send + Sync {
    /// 系统是否正在停止；停止时不再刷新后续站点。
    fn stopped(&self) -> bool;
    /// 更新任务进度。
    fn progress(&self, value: f64, text: &str, data: Option<Map<String, Value>>);
}

/// 站点数据刷新。
#[derive(Clone)]
pub struct SiteData {
    access: Arc<SiteAccess>,
    notifier: Arc<dyn SiteNotifier>,
}

type Outcome<T> = Result<T, String>;

fn message(error: &impl ToString) -> String {
    error.to_string()
}

/// 用户等级是否属于贵宾；贵宾不受分享率限制。
fn is_vip(level: &Value) -> bool {
    level
        .as_str()
        .is_some_and(|level| level.contains("贵宾") || level.to_lowercase().contains("vi"))
}

/// 事件载荷中的站点域名；完整地址换算成站点键，没有域名时为 `None`。
fn event_domain(data: &Value) -> Outcome<Option<String>> {
    let Some(domain) = data
        .get("domain")
        .filter(|domain| truthy(Some(domain)))
        .map(py_str)
    else {
        return Ok(None);
    };
    if domain.starts_with("http") {
        return site_domain(Some(&domain))
            .map(Some)
            .map_err(|e| message(&e));
    }
    Ok(Some(domain))
}

fn percent(finished: usize, total: usize) -> f64 {
    let float = |count: usize| f64::from(u32::try_from(count).unwrap_or(u32::MAX));
    float(finished) / float(total) * 100.0
}

fn object(value: Value) -> Option<Map<String, Value>> {
    match value {
        Value::Object(map) => Some(map),
        _ => None,
    }
}

impl SiteData {
    /// 组合。
    #[must_use]
    pub fn new(access: Arc<SiteAccess>, notifier: Arc<dyn SiteNotifier>) -> Self {
        Self { access, notifier }
    }

    async fn connection(&self) -> Outcome<sqlx::pool::PoolConnection<sqlx::Postgres>> {
        self.access.pool().acquire().await.map_err(|e| message(&e))
    }

    async fn indexer(&self, domain: &str) -> Outcome<Option<Value>> {
        let indexer = self
            .access
            .sites()?
            .indexer(domain)
            .await
            .map_err(|e| format!("站点资源不可用：{e}"))?;
        Ok(Some(indexer).filter(|indexer| truthy(Some(indexer))))
    }

    /// 刷新一个站点：保存用户数据，发布 `SiteRefreshed`，通知未读消息与低分享率。
    ///
    /// 站点没有对应的解析器时为 `None`；没有取到用户时返回带 `err_msg` 的数据，不保存也不通知。
    ///
    /// # Errors
    ///
    /// 站点地址无效或数据库错误。
    pub async fn refresh(&self, site: &Value) -> Outcome<Option<UserData>> {
        let Some(data) = self.access.refresh_userdata(site).await else {
            return Ok(None);
        };
        if !truthy(data.get("userid")) || !truthy(Some(site)) {
            return Ok(Some(data));
        }
        let address = Some(text_or_empty(site.get("domain")))
            .filter(|domain| !domain.is_empty())
            .unwrap_or_else(|| text_or_empty(site.get("url")));
        let domain = site_domain(Some(&address)).map_err(|e| message(&e))?;
        let name = Some(text_or_empty(site.get("name")))
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| domain.clone());
        // 站点只给出未读数时没法按消息去重，写库前先与上次成功的记录比较。
        let unread_unchanged = self.unread_unchanged(&domain, &data).await?;
        let time = now(self.access.tz());
        repository::update_userdata(
            &mut *self.connection().await?,
            &domain,
            &name,
            &data,
            &time.strftime("%Y-%m-%d").to_string(),
            &time.strftime("%H:%M:%S").to_string(),
        )
        .await
        .map_err(|e| message(&e))?;
        self.notifier
            .site_refreshed(site.get("id").cloned().unwrap_or_default());
        if !unread_unchanged {
            self.post_unread(site, &data).await?;
        }
        if let Some(ratio) = data.get("ratio").filter(|ratio| {
            ratio
                .as_f64()
                .is_some_and(|number| number != 0.0 && number < 1.0)
        }) && !data.get("user_level").is_some_and(is_vip)
        {
            self.notifier
                .post_message(SiteMessage {
                    title: "【站点分享率低预警】".to_owned(),
                    text: Some(format!(
                        "站点 {} 分享率 {}，请注意！",
                        site_name(site),
                        py_str(ratio)
                    )),
                    link: None,
                    source: None,
                })
                .await;
        }
        Ok(Some(data))
    }

    /// 站点只给出未读数，并且与最近一次成功记录相同。
    async fn unread_unchanged(&self, domain: &str, data: &UserData) -> Outcome<bool> {
        let unread = int_or_zero(data.get("message_unread")).unwrap_or(0);
        if unread == 0 || truthy(data.get("message_unread_contents")) {
            return Ok(false);
        }
        let records = repository::userdata_latest(&mut *self.connection().await?, None)
            .await
            .map_err(|e| message(&e))?;
        Ok(records
            .iter()
            .find(|record| {
                record.domain.as_deref() == Some(domain)
                    && record.err_msg.as_deref().unwrap_or_default().is_empty()
            })
            .is_some_and(|record| record.message_unread == Some(unread)))
    }

    /// 通知未读消息；带来源标识的消息已经通知过就跳过。
    async fn post_unread(&self, site: &Value, data: &UserData) -> Outcome<()> {
        let unread = int_or_zero(data.get("message_unread")).unwrap_or(0);
        if unread == 0 {
            return Ok(());
        }
        let name = site_name(site);
        let link = site.get("url").and_then(Value::as_str).map(str::to_owned);
        let contents = data
            .get("message_unread_contents")
            .and_then(Value::as_array)
            .filter(|contents| !contents.is_empty());
        let Some(contents) = contents else {
            self.notifier
                .post_message(SiteMessage {
                    title: format!("站点 {name} 收到 {unread} 条新消息，请登陆查看"),
                    text: None,
                    link,
                    source: None,
                })
                .await;
            return Ok(());
        };
        for item in contents {
            let field = |index: usize| item.get(index).map_or("None".to_owned(), py_str);
            let source = item
                .get(3)
                .and_then(Value::as_str)
                .filter(|source| !source.is_empty());
            if let Some(source) = source
                && notified(&mut *self.connection().await?, source)
                    .await
                    .map_err(|e| message(&e))?
            {
                continue;
            }
            self.notifier
                .post_message(SiteMessage {
                    title: format!("【站点 {name} 消息】"),
                    text: Some(format!(
                        "时间：{}\n标题：{}\n内容：\n{}",
                        field(1),
                        field(0),
                        field(2)
                    )),
                    link: link.clone(),
                    source: source.map(str::to_owned),
                })
                .await;
        }
        Ok(())
    }

    /// 刷新全部启用的站点，返回各站点名称对应的数据；系统正在停止时中断并返回 `None`。
    ///
    /// # Errors
    ///
    /// 站点资源不可用、站点地址无效或数据库错误；此前刷新的站点已保存。
    pub async fn refresh_all(&self, host: &dyn RefreshHost) -> Outcome<Option<Map<String, Value>>> {
        let mut sites = self
            .access
            .sites()?
            .indexers()
            .await
            .map_err(|e| format!("站点资源不可用：{e}"))?;
        sites.retain(|site| truthy(site.get("is_active")));
        let total = sites.len();
        host.progress(
            0.0,
            &format!("开始刷新站点数据，共 {total} 个站点 ..."),
            object(json!({"total": total, "finished": 0})),
        );
        let mut results = Map::new();
        let mut updated = false;
        for (finished, site) in sites.iter().enumerate() {
            if host.stopped() {
                return Ok(None);
            }
            let index = finished + 1;
            host.progress(
                percent(finished, total),
                &format!("正在刷新站点数据（{index}/{total}）{} ...", site_name(site)),
                object(json!({"total": total, "finished": finished, "current": site.get("id")})),
            );
            if let Some(data) = self.refresh(site).await?
                && truthy(data.get("userid"))
            {
                updated = true;
                let name = ["name", "domain"]
                    .map(|key| text_or_empty(site.get(key)))
                    .into_iter()
                    .find(|name| !name.is_empty());
                if let Some(name) = name {
                    results.insert(name, Value::Object(data));
                }
            }
            host.progress(
                percent(index, total),
                &format!("站点数据（{index}/{total}）刷新完成"),
                object(json!({"total": total, "finished": index})),
            );
        }
        if updated {
            self.notifier.site_refreshed("*".into());
        }
        host.progress(100.0, "站点数据刷新完成", None);
        Ok(Some(results))
    }

    /// 站点更新后刷新它的用户数据；没有索引定义的站点忽略。
    ///
    /// # Errors
    ///
    /// 同 [`SiteData::refresh`]，以及站点资源不可用。
    pub async fn on_updated_refresh(&self, event: &Value) -> Outcome<()> {
        if let Some(domain) = event_domain(event)?
            && let Some(site) = self.indexer(&domain).await?
        {
            self.refresh(&site).await?;
        }
        Ok(())
    }

    /// 站点更新后缓存它的图标。取不到图标时只记录默认地址，已有的图标保持不变。
    ///
    /// # Errors
    ///
    /// 站点资源不可用、页面或图标地址无效，或数据库错误。
    pub async fn on_updated_icon(&self, event: &Value) -> Outcome<()> {
        let Some(domain) = event_domain(event)? else {
            return Ok(());
        };
        let site = repository::get_by_domain(&mut *self.connection().await?, &domain)
            .await
            .map_err(|e| message(&e))?;
        let Some(site) = site else {
            tracing::warn!("未维护站点 {domain} 信息！");
            return Ok(());
        };
        let Some(indexer) = self.indexer(&domain).await? else {
            tracing::warn!("站点 {domain} 索引器不存在！");
            return Ok(());
        };
        tracing::info!("开始缓存站点 {} 图标 ...", site_name(&indexer));
        let field = |key: &str| indexer.get(key).and_then(Value::as_str);
        let (Some(url), Some(name)) = (field("domain"), field("name")) else {
            tracing::warn!("站点 {domain} 索引器缺少图标域名或名称！");
            return Ok(());
        };
        let ua = self.access.settings().site_ua(site.ua.as_deref());
        let (icon, content) = self.favicon(url, site.cookie.as_deref(), ua).await?;
        repository::update_icon(
            &mut *self.connection().await?,
            name,
            &domain,
            &icon,
            &content.map_or(String::new(), |content| STANDARD.encode(content)),
        )
        .await
        .map_err(|e| message(&e))?;
        tracing::info!("缓存站点 {name} 图标成功");
        Ok(())
    }

    /// 图标地址与内容；页面没有声明图标时用根目录的 `favicon.ico`。Cookie 只发给站点自己的来源。
    async fn favicon(
        &self,
        url: &str,
        cookie: Option<&str>,
        ua: Option<String>,
    ) -> Outcome<(String, Option<Vec<u8>>)> {
        let mut icon = urljoin(url, "favicon.ico").map_err(|e| message(&e))?;
        let cookie = cookie.filter(|cookie| !cookie.is_empty());
        let request = |url: &str, cookie: Option<&str>, timeout: u64| SiteRequest {
            url: url.to_owned(),
            cookie: cookie.map(str::to_owned),
            ua: ua.clone(),
            timeout: Some(timeout),
            ..SiteRequest::default()
        };
        let http = self.access.http();
        let page = open_get(http, request(url, cookie, 30), RedirectPolicy::Page).await;
        let Some(page) = page.filter(|page| page.status < 400) else {
            tracing::error!("获取站点页面失败：{}", url_origin_for_log(url));
            return Ok((icon, None));
        };
        if let Some(link) = icon_link(&page.text)? {
            icon = urljoin(url, &link).map_err(|e| message(&e))?;
        }
        let cookie = cookie.filter(|_| same_origin(url, &icon));
        let response = open_get(http, request(&icon, cookie, 15), RedirectPolicy::Page).await;
        let content = response
            .filter(|response| response.status < 400)
            .map(|response| response.content);
        if content.is_none() {
            tracing::error!("获取站点图标失败：{}", url_origin_for_log(&icon));
        }
        Ok((icon, content))
    }

    /// 站点更新后删除它的站点配置（键以 `site.<主机标签>` 开头的系统配置）。
    ///
    /// # Errors
    ///
    /// 域名没有上级标签，或数据库错误。
    pub async fn on_updated_clear(&self, event: &Value) -> Outcome<()> {
        let Some(domain) = event
            .get("domain")
            .filter(|domain| truthy(Some(domain)))
            .map(py_str)
        else {
            return Ok(());
        };
        let label = host_label(&domain)
            .map_err(|e| message(&e))?
            .ok_or_else(|| format!("站点域名 {domain} 没有上级标签"))?;
        let keys: Vec<String> =
            sqlx::query_scalar("DELETE FROM systemconfig WHERE starts_with(key, $1) RETURNING key")
                .bind(format!("site.{label}"))
                .fetch_all(self.access.pool())
                .await
                .map_err(|e| message(&e))?;
        for key in keys {
            tracing::info!("清理站点配置：{key}");
        }
        Ok(())
    }
}

/// 来源标识是否已有消息记录（Python `MessageOper.exists_by_source`）。
async fn notified(conn: &mut PgConnection, source: &str) -> Result<bool, SiteError> {
    Ok(
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM message WHERE source = $1)")
            .bind(source)
            .fetch_one(conn)
            .await?,
    )
}
