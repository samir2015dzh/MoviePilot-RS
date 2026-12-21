//! 站点写用例（Python `app/application/site/mutation.py` 的 `SiteMutationCommand`）。
//!
//! 每个用例在一个事务里完成校验、暂存与提交；提交成功后才返回需要发布的站点事件（`SiteUpdated`、
//! `SiteDeleted`），由调用方投递到事件总线，与 Python “事件只在提交后发送”一致。
//! 新增站点要的认证等级与站点索引定义来自闭源资源包：认证等级由调用方传入，索引定义经
//! [`SiteIndexerCatalog`] 端口取得，资源包接通前按“不可用”处理（工单 #61、#63）。

use std::future::Future;
use std::pin::Pin;

use serde_json::{Map, Value, json};
use sqlx::PgPool;

use crate::domain::{normalize_site_url, site_domain};
use crate::error::{SiteError, SiteResult};
use crate::repository::{self, SiteMutation, py_strip};

/// 异步端口的返回值。
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// 站点索引定义来源（Python `SitesHelper().async_get_indexer`）。
pub trait SiteIndexerCatalog: Send + Sync + std::fmt::Debug {
    /// 按站点键取索引定义；站点不受支持或资源包不可用时为 `None`。
    fn indexer<'a>(&'a self, domain: &'a str) -> BoxFuture<'a, Option<Map<String, Value>>>;
}

/// 资源包接通前的索引定义来源：一律不可用。
#[derive(Debug, Clone, Copy, Default)]
pub struct UnavailableCatalog;

impl SiteIndexerCatalog for UnavailableCatalog {
    fn indexer<'a>(&'a self, _domain: &'a str) -> BoxFuture<'a, Option<Map<String, Value>>> {
        Box::pin(async { None })
    }
}

/// 提交后需要发布的站点事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SiteEvent {
    /// `SiteUpdated` 及其载荷。
    Updated(Value),
    /// `SiteDeleted` 及其载荷。
    Deleted(Value),
}

/// 写用例的结果（Python `SiteWriteResult`）与提交后要发布的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiteMutationOutcome {
    /// 是否成功。
    pub success: bool,
    /// 结果或失败原因。
    pub message: String,
    /// 提交成功后要发布的事件。
    pub event: Option<SiteEvent>,
}

impl SiteMutationOutcome {
    fn fail(message: impl Into<String>) -> Self {
        Self {
            success: false,
            message: message.into(),
            event: None,
        }
    }

    fn ok(event: Option<SiteEvent>) -> Self {
        Self {
            success: true,
            message: String::new(),
            event,
        }
    }
}

/// 新增站点（Python `SiteMutationCommand.create`）。`payload` 是 pydantic `Site` 的 `model_dump()`；
/// `auth_level` 为用户认证等级（低于 2 时不能使用站点功能）；`now` 为省略修改时间时写入的时间文本。
///
/// # Errors
///
/// 地址无法切分、写入字段非法、数据库错误（Python 抛出异常，接口返回 500）。
pub async fn create(
    pool: &PgPool,
    payload: &Map<String, Value>,
    auth_level: i64,
    catalog: &dyn SiteIndexerCatalog,
    now: &str,
) -> SiteResult<SiteMutationOutcome> {
    let raw_url = match payload.get("url") {
        Some(Value::String(url)) => py_strip(url).to_owned(),
        _ => String::new(),
    };
    if raw_url.is_empty() {
        return Ok(SiteMutationOutcome::fail("站点地址不能为空"));
    }
    if auth_level < 2 {
        return Ok(SiteMutationOutcome::fail(
            "用户未通过认证，无法使用站点功能！",
        ));
    }
    let domain = site_domain(Some(&raw_url))?;
    let Some(site_info) = catalog.indexer(&domain).await.filter(|m| !m.is_empty()) else {
        return Ok(SiteMutationOutcome::fail(
            "该站点不支持，请检查站点域名是否正确",
        ));
    };
    let mut tx = pool.begin().await?;
    if repository::get_by_domain(&mut tx, &domain).await?.is_some() {
        return Ok(SiteMutationOutcome::fail(format!("{domain} 站点己存在")));
    }
    let mut values: Vec<(String, Value)> = payload
        .iter()
        .filter(|(k, _)| k.as_str() != "id")
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let set = |values: &mut Vec<(String, Value)>, key: &str, value: Value| {
        if let Some(slot) = values.iter_mut().find(|(k, _)| k == key) {
            slot.1 = value;
        } else {
            values.push((key.to_owned(), value));
        }
    };
    set(&mut values, "domain", Value::from(domain.as_str()));
    set(
        &mut values,
        "url",
        Value::from(normalize_site_url(&raw_url)?),
    );
    set(
        &mut values,
        "name",
        site_info.get("name").cloned().unwrap_or(Value::Null),
    );
    set(
        &mut values,
        "public",
        Value::from(i64::from(
            site_info.get("public").is_some_and(crate::truthy),
        )),
    );
    let mutation = SiteMutation::new(values)?;
    match repository::insert(&mut tx, &mutation, now).await {
        Ok(_) => {}
        Err(SiteError::DomainConflict) => {
            tx.rollback().await?;
            return Ok(SiteMutationOutcome::fail(format!("{domain} 站点已存在")));
        }
        Err(other) => return Err(other),
    }
    tx.commit().await?;
    Ok(SiteMutationOutcome::ok(Some(SiteEvent::Updated(
        json!({"domain": domain}),
    ))))
}

/// 更新站点（Python `SiteMutationCommand.update`）：地址规范化为 `scheme://netloc/`、域名按地址重算，
/// 请求体的其余字段整体覆盖。
///
/// # Errors
///
/// 同 [`create`]。
pub async fn update(
    pool: &PgPool,
    payload: &Map<String, Value>,
) -> SiteResult<SiteMutationOutcome> {
    let site_id = payload
        .get("id")
        .and_then(Value::as_i64)
        .filter(|id| *id != 0);
    let mut tx = pool.begin().await?;
    let Some(site_id) = site_id else {
        return Ok(SiteMutationOutcome::fail("站点不存在"));
    };
    if repository::get(&mut tx, site_id).await?.is_none() {
        return Ok(SiteMutationOutcome::fail("站点不存在"));
    }
    let raw_url = match payload.get("url") {
        Some(Value::String(url)) => py_strip(url).to_owned(),
        _ => String::new(),
    };
    let normalized_url = normalize_site_url(&raw_url)?;
    let normalized_domain = site_domain(Some(&normalized_url))?;
    let mut values: Vec<(String, Value)> = Vec::new();
    for (key, value) in payload {
        match key.as_str() {
            "id" => {}
            "url" => values.push((key.clone(), Value::from(normalized_url.as_str()))),
            "domain" => values.push((key.clone(), Value::from(normalized_domain.as_str()))),
            _ => values.push((key.clone(), value.clone())),
        }
    }
    if !payload.contains_key("url") {
        values.push(("url".to_owned(), Value::from(normalized_url.as_str())));
    }
    if !payload.contains_key("domain") {
        values.push(("domain".to_owned(), Value::from(normalized_domain.as_str())));
    }
    let mutation = SiteMutation::new(values)?;
    match repository::update(&mut tx, site_id, &mutation).await {
        Ok(_) => {}
        Err(SiteError::DomainConflict) => {
            tx.rollback().await?;
            return Ok(SiteMutationOutcome::fail(format!(
                "{normalized_domain} 站点已存在"
            )));
        }
        Err(other) => return Err(other),
    }
    tx.commit().await?;
    Ok(SiteMutationOutcome::ok(Some(SiteEvent::Updated(json!({
        "site_id": site_id,
        "domain": normalized_domain,
        "name": payload.get("name").cloned().unwrap_or(Value::Null),
        "site_url": normalized_url,
    })))))
}

/// 直接保存站点 Cookie 与可选 User-Agent（Python `set_cookie`），不改写其他配置。
///
/// # Errors
///
/// 数据库错误。
pub async fn set_cookie(
    pool: &PgPool,
    site_id: i64,
    cookie: &str,
    ua: Option<&str>,
) -> SiteResult<SiteMutationOutcome> {
    let mut tx = pool.begin().await?;
    let Some(site) = repository::get(&mut tx, site_id).await? else {
        return Ok(SiteMutationOutcome::fail("站点不存在"));
    };
    let mut values = vec![("cookie".to_owned(), Value::from(cookie))];
    if let Some(ua) = ua {
        values.push(("ua".to_owned(), Value::from(ua)));
    }
    repository::update(&mut tx, site_id, &SiteMutation::new(values)?).await?;
    tx.commit().await?;
    Ok(SiteMutationOutcome::ok(Some(SiteEvent::Updated(json!({
        "site_id": site_id,
        "domain": site.domain,
        "name": site.name,
        "site_url": site.url,
    })))))
}

/// 在同一事务中更新优先级（Python `update_priorities`）；不发布事件。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_priorities(
    pool: &PgPool,
    priorities: &[(i64, i64)],
) -> SiteResult<SiteMutationOutcome> {
    let mut tx = pool.begin().await?;
    repository::update_priorities(&mut tx, priorities).await?;
    tx.commit().await?;
    Ok(SiteMutationOutcome::ok(None))
}

/// 删除站点（Python `delete`）：站点不存在也算成功，提交后发布 `SiteDeleted`。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete(pool: &PgPool, site_id: i64) -> SiteResult<SiteMutationOutcome> {
    let mut tx = pool.begin().await?;
    repository::delete(&mut tx, site_id).await?;
    tx.commit().await?;
    Ok(SiteMutationOutcome::ok(Some(SiteEvent::Deleted(
        json!({"site_id": site_id}),
    ))))
}

/// 清空全部站点（Python `reset`），提交后发布通配的 `SiteDeleted`。
///
/// # Errors
///
/// 数据库错误。
pub async fn reset(pool: &PgPool) -> SiteResult<SiteMutationOutcome> {
    let mut tx = pool.begin().await?;
    repository::reset(&mut tx).await?;
    tx.commit().await?;
    Ok(SiteMutationOutcome::ok(Some(SiteEvent::Deleted(
        json!({"site_id": "*"}),
    ))))
}
