//! 四张站点表的仓储（Python `app/db/oper/site.py` 的 `SiteOper`、`app/db/models/site*.py` 的类方法，
//! 以及 `app/db/adapters/site.py` 的 `TransactionalSiteRepository`、`SessionSiteRepository`）。
//!
//! 每个函数接收调用方的连接，事务边界由调用方决定（同 `mp-history`）。新增与改域名前取得
//! `LOCK TABLE site IN SHARE ROW EXCLUSIVE MODE` 再查重，防止先查后插的竞争（Python
//! `_check_site_domain`），锁随调用方事务提交或回滚释放。时间文本由调用方按宿主本地时区格式化后传入。

use serde_json::{Map, Value};
use sqlx::{PgConnection, Postgres, QueryBuilder, Row};

use crate::error::{SiteError, SiteResult};
use crate::model::{
    SITE_COLUMNS, STATISTIC_COLUMNS, SiteIconRecord, SiteRecord, SiteStatisticRecord,
    SiteUserDataRecord, USERDATA_COLUMNS,
};

// ---------------------------------------------------------------------------
// 写入字段
// ---------------------------------------------------------------------------

/// 列的取值类型（决定绑定方式）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Text,
    Int,
    Float,
    Bool,
    Json,
}

/// `site` 表允许写入的字段（Python `_SITE_MUTATION_FIELDS`）。
const SITE_FIELDS: [(&str, Kind); 21] = [
    ("name", Kind::Text),
    ("domain", Kind::Text),
    ("url", Kind::Text),
    ("pri", Kind::Int),
    ("rss", Kind::Text),
    ("cookie", Kind::Text),
    ("ua", Kind::Text),
    ("apikey", Kind::Text),
    ("token", Kind::Text),
    ("proxy", Kind::Int),
    ("filter", Kind::Text),
    ("render", Kind::Int),
    ("public", Kind::Int),
    ("note", Kind::Json),
    ("limit_interval", Kind::Int),
    ("limit_count", Kind::Int),
    ("limit_seconds", Kind::Int),
    ("timeout", Kind::Int),
    ("is_active", Kind::Bool),
    ("lst_mod_date", Kind::Text),
    ("downloader", Kind::Text),
];

/// 入库前裁剪首尾空白的字段（Python `_SITE_TRIMMED_STRING_FIELDS`）。
const TRIMMED_FIELDS: [&str; 5] = ["ua", "cookie", "rss", "apikey", "token"];

/// `siteuserdata` 表允许写入的字段（Python `_SITE_USERDATA_MUTATION_FIELDS`）。
const USERDATA_FIELDS: [(&str, Kind); 20] = [
    ("domain", Kind::Text),
    ("name", Kind::Text),
    ("username", Kind::Text),
    ("userid", Kind::Text),
    ("user_level", Kind::Text),
    ("join_at", Kind::Text),
    ("bonus", Kind::Float),
    ("upload", Kind::Float),
    ("download", Kind::Float),
    ("ratio", Kind::Float),
    ("seeding", Kind::Float),
    ("leeching", Kind::Float),
    ("seeding_size", Kind::Float),
    ("leeching_size", Kind::Float),
    ("seeding_info", Kind::Json),
    ("message_unread", Kind::Int),
    ("message_unread_contents", Kind::Json),
    ("err_msg", Kind::Text),
    ("updated_day", Kind::Text),
    ("updated_time", Kind::Text),
];

/// 新增用户数据时的模型默认值（Python `SiteUserData` 列的 `default`）。`SQLAlchemy` 插入时，省略的列与
/// 值为 `None` 的列都取默认值；`ratio`（`evaluates_none`）与 JSON 列只在省略时取默认值，显式 `None` 照写。
const USERDATA_DEFAULTS: [(&str, &str, bool); 11] = [
    ("bonus", "0", true),
    ("upload", "0", true),
    ("download", "0", true),
    ("ratio", "0", false),
    ("seeding", "0", true),
    ("leeching", "0", true),
    ("seeding_size", "0", true),
    ("leeching_size", "0", true),
    ("seeding_info", "[]", false),
    ("message_unread", "0", true),
    ("message_unread_contents", "[]", false),
];

/// 新增站点时的模型默认值（Python `Site` 列的 `default`）：省略或值为 `None` 时取默认值
/// （`lst_mod_date` 由调用方给出）。
const SITE_DEFAULTS: [(&str, &str); 6] = [
    ("pri", "1"),
    ("limit_interval", "0"),
    ("limit_count", "0"),
    ("limit_seconds", "0"),
    ("timeout", "15"),
    ("is_active", "true"),
];

fn kind_of(fields: &[(&str, Kind)], name: &str) -> Option<Kind> {
    fields.iter().find(|(n, _)| *n == name).map(|(_, k)| *k)
}

/// 一次站点新增或更新的字段（Python `SiteMutation`）：只接受站点模型字段，`ua`、`cookie`、`rss`、
/// `apikey`、`token` 的字符串值裁剪首尾空白；保持传入顺序。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SiteMutation {
    values: Vec<(String, Value)>,
}

impl SiteMutation {
    /// 校验并规范化。
    ///
    /// # Errors
    ///
    /// 含站点模型外的字段（报告按名称排序后的全部未知字段）。
    pub fn new(values: impl IntoIterator<Item = (String, Value)>) -> SiteResult<Self> {
        let values: Vec<(String, Value)> = values
            .into_iter()
            .map(|(key, value)| {
                let value = match value {
                    Value::String(s) if TRIMMED_FIELDS.contains(&key.as_str()) => {
                        Value::String(py_strip(&s).to_owned())
                    }
                    other => other,
                };
                (key, value)
            })
            .collect();
        let mut unknown: Vec<&str> = values
            .iter()
            .map(|(k, _)| k.as_str())
            .filter(|k| kind_of(&SITE_FIELDS, k).is_none())
            .collect();
        if !unknown.is_empty() {
            unknown.sort_unstable();
            unknown.dedup();
            return Err(SiteError::UnknownField(unknown.join(", ")));
        }
        Ok(Self { values })
    }

    /// 字段值。
    #[must_use]
    pub fn get(&self, name: &str) -> Option<&Value> {
        self.values.iter().find(|(k, _)| k == name).map(|(_, v)| v)
    }

    /// 字段与值。
    #[must_use]
    pub fn values(&self) -> &[(String, Value)] {
        &self.values
    }
}

/// Python `str.strip()`（Unicode 空白）。
pub(crate) fn py_strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// JSON 列的写入文本：`SQLAlchemy` `JSON` 列把 Python `None` 也写成 JSON `null`。
fn json_text(value: &Value) -> String {
    mp_core::pyjson::dumps_default(value)
}

fn push_bind(builder: &mut QueryBuilder<Postgres>, kind: Kind, value: &Value) {
    match kind {
        Kind::Text => {
            builder.push_bind(match value {
                // 站点接口给出的用户 ID 是整数，文本列照样保存
                Value::Number(number) => Some(number.to_string()),
                other => other.as_str().map(str::to_owned),
            });
        }
        Kind::Int => {
            builder.push_bind(match value {
                Value::Bool(b) => Some(i64::from(*b)),
                other => other.as_i64(),
            });
        }
        Kind::Float => {
            builder.push_bind(match value {
                Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
                other => other.as_f64(),
            });
        }
        Kind::Bool => {
            builder.push_bind(value.as_bool());
        }
        Kind::Json => {
            builder.push_bind(json_text(value));
            builder.push("::json");
        }
    }
}

/// `UPDATE ... SET` 的一项赋值。JSON 列与 `SQLAlchemy` 的变更检测一致：新值与旧值解码后相等（SQL `NULL` 与
/// JSON `null` 都算 `None`）时不写，保留原文。
fn push_assign(builder: &mut QueryBuilder<Postgres>, name: &str, kind: Kind, value: &Value) {
    builder.push(name);
    builder.push(" = ");
    if kind == Kind::Json {
        builder.push(format!(
            "CASE WHEN COALESCE({name}::jsonb, 'null'::jsonb) = "
        ));
        builder.push_bind(json_text(value));
        builder.push(format!("::jsonb THEN {name} ELSE "));
        push_bind(builder, kind, value);
        builder.push(" END");
    } else {
        push_bind(builder, kind, value);
    }
}

// ---------------------------------------------------------------------------
// 站点查询
// ---------------------------------------------------------------------------

/// 站点列表与计数共用的筛选（Python `_site_conditions`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SiteFilter {
    /// 启用状态
    pub is_active: Option<bool>,
    /// 名称包含（不区分大小写，不解释通配符）
    pub name: Option<String>,
    /// 站点主键（与 `domains` 任一命中即可；两者都给出但都为空时不匹配任何站点）
    pub site_ids: Option<Vec<i64>>,
    /// 站点域名
    pub domains: Option<Vec<String>>,
}

fn push_site_conditions(builder: &mut QueryBuilder<Postgres>, filter: &SiteFilter) {
    let mut first = true;
    let mut next = |builder: &mut QueryBuilder<Postgres>| {
        builder.push(if first { " WHERE " } else { " AND " });
        first = false;
    };
    if let Some(active) = filter.is_active {
        next(builder);
        builder.push(if active {
            "is_active IS true"
        } else {
            "is_active IS false"
        });
    }
    if let Some(name) = filter.name.as_deref().filter(|n| !n.is_empty()) {
        next(builder);
        let escaped = name
            .replace('\\', "\\\\")
            .replace('%', "\\%")
            .replace('_', "\\_");
        builder.push("name ILIKE ");
        builder.push_bind(format!("%{escaped}%"));
        builder.push(" ESCAPE '\\'");
    }
    if filter.site_ids.is_some() || filter.domains.is_some() {
        next(builder);
        let ids = filter.site_ids.clone().filter(|v| !v.is_empty());
        let domains = filter.domains.clone().filter(|v| !v.is_empty());
        match (ids, domains) {
            (None, None) => {
                builder.push("false");
            }
            (Some(ids), None) => {
                builder.push("id = ANY(");
                builder.push_bind(ids);
                builder.push(")");
            }
            (None, Some(domains)) => {
                builder.push("domain = ANY(");
                builder.push_bind(domains);
                builder.push(")");
            }
            (Some(ids), Some(domains)) => {
                builder.push("(id = ANY(");
                builder.push_bind(ids);
                builder.push(") OR domain = ANY(");
                builder.push_bind(domains);
                builder.push("))");
            }
        }
    }
}

fn push_page(builder: &mut QueryBuilder<Postgres>, page: Option<(i64, i64)>) {
    if let Some((page, count)) = page {
        builder.push(" OFFSET ");
        builder.push_bind((page - 1).saturating_mul(count));
        builder.push(" LIMIT ");
        builder.push_bind(count);
    }
}

async fn fetch_sites(
    conn: &mut PgConnection,
    mut builder: QueryBuilder<Postgres>,
) -> SiteResult<Vec<SiteRecord>> {
    let rows = builder.build().fetch_all(&mut *conn).await?;
    rows.iter().map(SiteRecord::from_row).collect()
}

async fn fetch_one_site(
    conn: &mut PgConnection,
    clause: &str,
    bind: Value,
) -> SiteResult<Option<SiteRecord>> {
    let mut builder = QueryBuilder::new(format!("SELECT {SITE_COLUMNS} FROM site WHERE {clause} "));
    match bind {
        Value::Number(n) => {
            builder.push_bind(n.as_i64());
        }
        Value::String(s) => {
            builder.push_bind(s);
        }
        _ => {
            builder.push_bind(Option::<String>::None);
        }
    }
    builder.push(" LIMIT 1");
    Ok(fetch_sites(conn, builder).await?.into_iter().next())
}

/// 按主键读取站点。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn get(conn: &mut PgConnection, site_id: i64) -> SiteResult<Option<SiteRecord>> {
    fetch_one_site(conn, "id =", Value::from(site_id)).await
}

/// 按域名读取站点（多条时取第一条）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn get_by_domain(
    conn: &mut PgConnection,
    domain: &str,
) -> SiteResult<Option<SiteRecord>> {
    fetch_one_site(conn, "domain =", Value::from(domain)).await
}

/// 按名称读取站点。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn get_by_name(conn: &mut PgConnection, name: &str) -> SiteResult<Option<SiteRecord>> {
    fetch_one_site(conn, "name =", Value::from(name)).await
}

/// 全部站点（不排序，Python `async_list`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list(conn: &mut PgConnection) -> SiteResult<Vec<SiteRecord>> {
    fetch_sites(
        conn,
        QueryBuilder::new(format!("SELECT {SITE_COLUMNS} FROM site")),
    )
    .await
}

/// 已启用站点（Python `async_list_active`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_active(conn: &mut PgConnection) -> SiteResult<Vec<SiteRecord>> {
    fetch_sites(
        conn,
        QueryBuilder::new(format!(
            "SELECT {SITE_COLUMNS} FROM site WHERE is_active IS true"
        )),
    )
    .await
}

/// 按筛选、优先级（`pri, id`）与可选分页窗口读取站点（Python `async_list_order_by_pri`）。
///
/// # Errors
///
/// 同 [`get`]。
pub async fn list_ordered(
    conn: &mut PgConnection,
    filter: &SiteFilter,
    page: Option<(i64, i64)>,
) -> SiteResult<Vec<SiteRecord>> {
    let mut builder = QueryBuilder::new(format!("SELECT {SITE_COLUMNS} FROM site"));
    push_site_conditions(&mut builder, filter);
    builder.push(" ORDER BY pri, id");
    push_page(&mut builder, page);
    fetch_sites(conn, builder).await
}

/// 与 [`list_ordered`] 相同筛选的数量（Python `async_count_sites`）。
///
/// # Errors
///
/// 数据库错误。
pub async fn count_sites(conn: &mut PgConnection, filter: &SiteFilter) -> SiteResult<i64> {
    let mut builder = QueryBuilder::new("SELECT count(*) FROM site");
    push_site_conditions(&mut builder, filter);
    Ok(builder.build_query_scalar::<i64>().fetch_one(conn).await?)
}

/// 一组主键对应的非空域名（Python `get_domains_by_ids`）。
///
/// # Errors
///
/// 数据库错误。
pub async fn get_domains_by_ids(conn: &mut PgConnection, ids: &[i64]) -> SiteResult<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let rows: Vec<Option<String>> =
        sqlx::query_scalar("SELECT domain FROM site WHERE id = ANY($1)")
            .bind(ids.to_vec())
            .fetch_all(conn)
            .await?;
    Ok(rows.into_iter().flatten().collect())
}

// ---------------------------------------------------------------------------
// 站点写入
// ---------------------------------------------------------------------------

/// 取得站点域名准入锁后重新检查域名（Python `_check_site_domain`）。`domain` 为 `None` 时不加锁。
///
/// # Errors
///
/// 已有另一站点占用域名时为 [`SiteError::DomainConflict`]；数据库错误。
pub async fn check_domain(
    conn: &mut PgConnection,
    domain: Option<&str>,
    site_id: Option<i64>,
) -> SiteResult<()> {
    let Some(domain) = domain else {
        return Ok(());
    };
    sqlx::query("LOCK TABLE site IN SHARE ROW EXCLUSIVE MODE")
        .execute(&mut *conn)
        .await?;
    let found: Option<i32> = if let Some(site_id) = site_id {
        sqlx::query_scalar("SELECT id FROM site WHERE domain = $1 AND id != $2 LIMIT 1")
            .bind(domain)
            .bind(site_id)
            .fetch_optional(&mut *conn)
            .await?
    } else {
        sqlx::query_scalar("SELECT id FROM site WHERE domain = $1 LIMIT 1")
            .bind(domain)
            .fetch_optional(&mut *conn)
            .await?
    };
    if found.is_some() {
        return Err(SiteError::DomainConflict);
    }
    Ok(())
}

/// 新增站点（Python `stage_create`）：先按域名取准入锁并查重，再插入。省略的 `lst_mod_date` 取
/// `default_mod_date`。返回新主键。
///
/// # Errors
///
/// 域名冲突、约束错误（如缺少站点名）或数据库错误。
pub async fn insert(
    conn: &mut PgConnection,
    mutation: &SiteMutation,
    default_mod_date: &str,
) -> SiteResult<i64> {
    check_domain(conn, mutation.get("domain").and_then(Value::as_str), None).await?;
    let mut values: Vec<(String, Value)> = mutation.values().to_vec();
    let defaults = SITE_DEFAULTS
        .iter()
        .map(|(name, text)| (*name, serde_json::from_str(text).unwrap_or(Value::Null)))
        .chain(std::iter::once((
            "lst_mod_date",
            Value::from(default_mod_date),
        )));
    for (name, default) in defaults {
        match values.iter_mut().find(|(k, _)| k == name) {
            Some((_, value)) if value.is_null() => *value = default,
            Some(_) => {}
            None => values.push((name.to_owned(), default)),
        }
    }
    let mut builder = QueryBuilder::new("INSERT INTO site (");
    let mut names = builder.separated(", ");
    for (name, _) in &values {
        names.push(name.as_str());
    }
    builder.push(") VALUES (");
    for (index, (name, value)) in values.iter().enumerate() {
        if index > 0 {
            builder.push(", ");
        }
        push_bind(
            &mut builder,
            kind_of(&SITE_FIELDS, name).unwrap_or(Kind::Text),
            value,
        );
    }
    builder.push(") RETURNING id");
    let id: i32 = builder.build_query_scalar().fetch_one(conn).await?;
    Ok(i64::from(id))
}

/// 更新站点字段（Python `stage_update`）：含 `domain` 时先取准入锁查重；站点不存在时返回 `false`。
///
/// # Errors
///
/// 域名冲突或数据库错误。
pub async fn update(
    conn: &mut PgConnection,
    site_id: i64,
    mutation: &SiteMutation,
) -> SiteResult<bool> {
    if let Some(domain) = mutation.get("domain") {
        check_domain(conn, domain.as_str(), Some(site_id)).await?;
    }
    if get(conn, site_id).await?.is_none() {
        return Ok(false);
    }
    if mutation.values().is_empty() {
        return Ok(true);
    }
    let mut builder = QueryBuilder::new("UPDATE site SET ");
    for (index, (name, value)) in mutation.values().iter().enumerate() {
        if index > 0 {
            builder.push(", ");
        }
        push_assign(
            &mut builder,
            name,
            kind_of(&SITE_FIELDS, name).unwrap_or(Kind::Text),
            value,
        );
    }
    builder.push(" WHERE id = ");
    builder.push_bind(site_id);
    builder.build().execute(conn).await?;
    Ok(true)
}

/// 删除站点（不存在时无操作）。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete(conn: &mut PgConnection, site_id: i64) -> SiteResult<()> {
    sqlx::query("DELETE FROM site WHERE id = $1")
        .bind(site_id)
        .execute(conn)
        .await?;
    Ok(())
}

/// 批量更新优先级（Python `stage_priorities`）：主键为 0 或站点不存在的项跳过。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_priorities(
    conn: &mut PgConnection,
    priorities: &[(i64, i64)],
) -> SiteResult<()> {
    for &(site_id, priority) in priorities {
        if site_id == 0 || get(conn, site_id).await?.is_none() {
            continue;
        }
        sqlx::query("UPDATE site SET pri = $1 WHERE id = $2")
            .bind(priority)
            .bind(site_id)
            .execute(&mut *conn)
            .await?;
    }
    Ok(())
}

/// 清空站点表（Python `stage_reset`）。
///
/// # Errors
///
/// 数据库错误。
pub async fn reset(conn: &mut PgConnection) -> SiteResult<()> {
    sqlx::query("DELETE FROM site").execute(conn).await?;
    Ok(())
}

/// 按域名更新 Cookie（Python `update_cookie`，字符串去首尾空白）。返回 `(成功, 说明)`。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_cookie(
    conn: &mut PgConnection,
    domain: &str,
    cookies: &str,
) -> SiteResult<(bool, &'static str)> {
    let Some(site) = get_by_domain(conn, domain).await? else {
        return Ok((false, "站点不存在"));
    };
    sqlx::query("UPDATE site SET cookie = $1 WHERE id = $2")
        .bind(py_strip(cookies))
        .bind(site.id)
        .execute(conn)
        .await?;
    Ok((true, "更新站点Cookie成功"))
}

/// 按域名更新 RSS 地址（Python `update_rss`）。返回 `(成功, 说明)`。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_rss(
    conn: &mut PgConnection,
    domain: &str,
    rss: &str,
) -> SiteResult<(bool, &'static str)> {
    let Some(site) = get_by_domain(conn, domain).await? else {
        return Ok((false, "站点不存在"));
    };
    sqlx::query("UPDATE site SET rss = $1 WHERE id = $2")
        .bind(rss)
        .bind(site.id)
        .execute(conn)
        .await?;
    Ok((true, "更新站点RSS地址成功"))
}

/// 比较生成请求前的站点快照后写入 RSS（Python `update_rss_if_unchanged`）：认证、地址与启用状态
/// 任一变化或站点已删除时不覆盖。返回 `(成功, 说明)`。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_rss_if_unchanged(
    conn: &mut PgConnection,
    expected: &SiteRecord,
    rss: &str,
) -> SiteResult<(bool, &'static str)> {
    // SQLAlchemy 的 `column == None` 生成 `IS NULL`；非空值逐列比较。
    let mut builder = QueryBuilder::new("UPDATE site SET rss = ");
    builder.push_bind(rss);
    builder.push(" WHERE id = ");
    builder.push_bind(expected.id);
    let texts = [
        ("domain", expected.domain.as_deref()),
        ("url", Some(expected.url.as_str())),
        ("rss", expected.rss.as_deref()),
        ("cookie", expected.cookie.as_deref()),
        ("ua", expected.ua.as_deref()),
        ("apikey", expected.apikey.as_deref()),
        ("token", expected.token.as_deref()),
    ];
    for (name, value) in texts {
        builder.push(format!(" AND {name}"));
        match value {
            Some(v) => {
                builder.push(" = ");
                builder.push_bind(v.to_owned());
            }
            None => {
                builder.push(" IS NULL");
            }
        }
    }
    let ints = [
        ("proxy", expected.proxy),
        ("timeout", expected.timeout),
        ("render", expected.render),
        ("public", expected.public),
    ];
    for (name, value) in ints {
        builder.push(format!(" AND {name}"));
        match value {
            Some(v) => {
                builder.push(" = ");
                builder.push_bind(v);
            }
            None => {
                builder.push(" IS NULL");
            }
        }
    }
    builder.push(" AND is_active");
    match expected.is_active {
        Some(v) => {
            builder.push(" = ");
            builder.push_bind(v);
        }
        None => {
            builder.push(" IS NULL");
        }
    }
    let affected = builder.build().execute(conn).await?.rows_affected();
    Ok(if affected == 1 {
        (true, "更新站点RSS地址成功")
    } else {
        (false, "站点配置已变化或已删除，未覆盖当前RSS地址")
    })
}

// ---------------------------------------------------------------------------
// 站点用户数据
// ---------------------------------------------------------------------------

async fn fetch_userdata(
    conn: &mut PgConnection,
    mut builder: QueryBuilder<Postgres>,
) -> SiteResult<Vec<SiteUserDataRecord>> {
    let rows = builder.build().fetch_all(&mut *conn).await?;
    rows.iter().map(SiteUserDataRecord::from_row).collect()
}

/// 指定站点（与可选日期）的用户数据，按日期、时间、主键倒序，可分页
/// （Python `async_get_userdata_by_domain`）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn userdata_by_domain(
    conn: &mut PgConnection,
    domain: &str,
    workdate: Option<&str>,
    page: Option<(i64, i64)>,
) -> SiteResult<Vec<SiteUserDataRecord>> {
    let mut builder = QueryBuilder::new(format!(
        "SELECT {USERDATA_COLUMNS} FROM siteuserdata WHERE domain = "
    ));
    builder.push_bind(domain.to_owned());
    if let Some(day) = workdate.filter(|d| !d.is_empty()) {
        builder.push(" AND updated_day = ");
        builder.push_bind(day.to_owned());
    }
    builder.push(" ORDER BY updated_day DESC, updated_time DESC, id DESC");
    push_page(&mut builder, page);
    fetch_userdata(conn, builder).await
}

/// [`userdata_by_domain`] 的数量。
///
/// # Errors
///
/// 数据库错误。
pub async fn count_userdata_by_domain(
    conn: &mut PgConnection,
    domain: &str,
    workdate: Option<&str>,
) -> SiteResult<i64> {
    let mut builder = QueryBuilder::new("SELECT count(*) FROM siteuserdata WHERE domain = ");
    builder.push_bind(domain.to_owned());
    if let Some(day) = workdate.filter(|d| !d.is_empty()) {
        builder.push(" AND updated_day = ");
        builder.push_bind(day.to_owned());
    }
    Ok(builder.build_query_scalar::<i64>().fetch_one(conn).await?)
}

const LATEST_JOIN: &str = " JOIN (SELECT domain, max(updated_day) AS latest_update_day FROM siteuserdata \
     WHERE err_msg IS NULL OR err_msg = '' GROUP BY domain) AS latest \
     ON siteuserdata.domain = latest.domain AND siteuserdata.updated_day = latest.latest_update_day";

/// 各站点最新有效日期的用户数据，按时间、主键倒序，可分页（Python `async_get_userdata_latest`）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn userdata_latest(
    conn: &mut PgConnection,
    page: Option<(i64, i64)>,
) -> SiteResult<Vec<SiteUserDataRecord>> {
    let columns = USERDATA_COLUMNS
        .split(", ")
        .map(|c| format!("siteuserdata.{c}"))
        .collect::<Vec<_>>()
        .join(", ");
    let mut builder = QueryBuilder::new(format!(
        "SELECT {columns} FROM siteuserdata{LATEST_JOIN} \
         ORDER BY siteuserdata.updated_time DESC, siteuserdata.id DESC"
    ));
    push_page(&mut builder, page);
    fetch_userdata(conn, builder).await
}

/// [`userdata_latest`] 的数量。
///
/// # Errors
///
/// 数据库错误。
pub async fn count_userdata_latest(conn: &mut PgConnection) -> SiteResult<i64> {
    Ok(sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM siteuserdata{LATEST_JOIN}"
    )))
    .fetch_one(conn)
    .await?)
}

/// 指定日期的全部用户数据（Python `get_userdata_by_date`）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn userdata_by_date(
    conn: &mut PgConnection,
    date: &str,
) -> SiteResult<Vec<SiteUserDataRecord>> {
    let mut builder = QueryBuilder::new(format!(
        "SELECT {USERDATA_COLUMNS} FROM siteuserdata WHERE updated_day = "
    ));
    builder.push_bind(date.to_owned());
    fetch_userdata(conn, builder).await
}

/// 写入当天的站点用户数据（Python `update_userdata`）：补上域名、站点名、日期与时间，`err_msg` 为空时
/// 写成空串；当天已有记录时只在没有错误信息时覆盖第一条，否则新增。
///
/// # Errors
///
/// 字段不在用户数据模型内或数据库错误。
pub async fn update_userdata(
    conn: &mut PgConnection,
    domain: &str,
    name: &str,
    payload: &Map<String, Value>,
    current_day: &str,
    current_time: &str,
) -> SiteResult<(bool, &'static str)> {
    let mut values = payload.clone();
    let err_msg = match values.get("err_msg") {
        Some(v) if mp_core_truthy(v) => v.clone(),
        _ => Value::from(""),
    };
    values.insert("domain".to_owned(), Value::from(domain));
    values.insert("name".to_owned(), Value::from(name));
    values.insert("updated_day".to_owned(), Value::from(current_day));
    values.insert("updated_time".to_owned(), Value::from(current_time));
    values.insert("err_msg".to_owned(), err_msg.clone());
    let mut unknown: Vec<&str> = values
        .keys()
        .map(String::as_str)
        .filter(|k| kind_of(&USERDATA_FIELDS, k).is_none())
        .collect();
    if !unknown.is_empty() {
        unknown.sort_unstable();
        return Err(SiteError::UnknownField(unknown.join(", ")));
    }
    let existing: Option<i32> = sqlx::query_scalar(
        "SELECT id FROM siteuserdata WHERE domain = $1 AND updated_day = $2 LIMIT 1",
    )
    .bind(domain)
    .bind(current_day)
    .fetch_optional(&mut *conn)
    .await?;
    if let Some(id) = existing {
        if !mp_core_truthy(&err_msg) {
            let mut builder = QueryBuilder::new("UPDATE siteuserdata SET ");
            for (index, (name, value)) in values.iter().enumerate() {
                if index > 0 {
                    builder.push(", ");
                }
                push_assign(
                    &mut builder,
                    name,
                    kind_of(&USERDATA_FIELDS, name).unwrap_or(Kind::Text),
                    value,
                );
            }
            builder.push(" WHERE id = ");
            builder.push_bind(id);
            builder.build().execute(conn).await?;
        }
    } else {
        for (name, default, replace_none) in USERDATA_DEFAULTS {
            let missing = match values.get(name) {
                None => true,
                Some(Value::Null) => replace_none,
                Some(_) => false,
            };
            if missing {
                values.insert(
                    name.to_owned(),
                    serde_json::from_str(default).unwrap_or(Value::Null),
                );
            }
        }
        let mut builder = QueryBuilder::new("INSERT INTO siteuserdata (");
        let mut names = builder.separated(", ");
        for name in values.keys() {
            names.push(name.as_str());
        }
        builder.push(") VALUES (");
        for (index, (name, value)) in values.iter().enumerate() {
            if index > 0 {
                builder.push(", ");
            }
            push_bind(
                &mut builder,
                kind_of(&USERDATA_FIELDS, name).unwrap_or(Kind::Text),
                value,
            );
        }
        builder.push(")");
        builder.build().execute(conn).await?;
    }
    Ok((true, "更新站点用户数据成功"))
}

fn mp_core_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

/// 分批删除指定日期之前的用户数据（Python `SiteUserData.delete_before`），返回删除行数。
///
/// # Errors
///
/// 数据库错误。
pub async fn delete_userdata_before(
    conn: &mut PgConnection,
    before_day: &str,
    limit: i64,
) -> SiteResult<u64> {
    let ids: Vec<i32> = sqlx::query_scalar(
        "SELECT id FROM siteuserdata WHERE updated_day < $1 ORDER BY updated_day ASC, id ASC LIMIT $2",
    )
    .bind(before_day)
    .bind(limit)
    .fetch_all(&mut *conn)
    .await?;
    if ids.is_empty() {
        return Ok(0);
    }
    Ok(sqlx::query("DELETE FROM siteuserdata WHERE id = ANY($1)")
        .bind(ids)
        .execute(conn)
        .await?
        .rows_affected())
}

// ---------------------------------------------------------------------------
// 站点图标
// ---------------------------------------------------------------------------

/// 按域名读取站点图标。
///
/// # Errors
///
/// 数据库错误。
pub async fn icon_by_domain(
    conn: &mut PgConnection,
    domain: &str,
) -> SiteResult<Option<SiteIconRecord>> {
    let row =
        sqlx::query("SELECT id, name, domain, url, base64 FROM siteicon WHERE domain = $1 LIMIT 1")
            .bind(domain)
            .fetch_optional(conn)
            .await?;
    row.as_ref().map(SiteIconRecord::from_row).transpose()
}

/// 写入站点图标（Python `update_icon`）：Base64 加上 `data:image/ico;base64,` 前缀；没有记录时新增，
/// 已有记录只在本次取到 Base64 时更新地址与内容。
///
/// # Errors
///
/// 数据库错误。
pub async fn update_icon(
    conn: &mut PgConnection,
    name: &str,
    domain: &str,
    icon_url: &str,
    icon_base64: &str,
) -> SiteResult<bool> {
    let icon_base64 = if icon_base64.is_empty() {
        String::new()
    } else {
        format!("data:image/ico;base64,{icon_base64}")
    };
    match icon_by_domain(conn, domain).await? {
        None => {
            sqlx::query("INSERT INTO siteicon (name, domain, url, base64) VALUES ($1, $2, $3, $4)")
                .bind(name)
                .bind(domain)
                .bind(icon_url)
                .bind(&icon_base64)
                .execute(conn)
                .await?;
        }
        Some(icon) if !icon_base64.is_empty() => {
            sqlx::query("UPDATE siteicon SET url = $1, base64 = $2 WHERE id = $3")
                .bind(icon_url)
                .bind(&icon_base64)
                .bind(icon.id)
                .execute(conn)
                .await?;
        }
        Some(_) => {}
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// 站点访问统计
// ---------------------------------------------------------------------------

/// 按域名读取站点统计。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn statistic_by_domain(
    conn: &mut PgConnection,
    domain: &str,
) -> SiteResult<Option<SiteStatisticRecord>> {
    let row = sqlx::query(sqlx::AssertSqlSafe(format!(
        "SELECT {STATISTIC_COLUMNS} FROM sitestatistic WHERE domain = $1 LIMIT 1"
    )))
    .bind(domain)
    .fetch_optional(conn)
    .await?;
    row.as_ref().map(SiteStatisticRecord::from_row).transpose()
}

/// 按主键顺序读取站点统计，可分页（Python `async_list_statistics`）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn list_statistics(
    conn: &mut PgConnection,
    page: Option<(i64, i64)>,
) -> SiteResult<Vec<SiteStatisticRecord>> {
    let mut builder = QueryBuilder::new(format!(
        "SELECT {STATISTIC_COLUMNS} FROM sitestatistic ORDER BY id"
    ));
    push_page(&mut builder, page);
    let rows = builder.build().fetch_all(conn).await?;
    rows.iter().map(SiteStatisticRecord::from_row).collect()
}

/// 站点统计记录数。
///
/// # Errors
///
/// 数据库错误。
pub async fn count_statistics(conn: &mut PgConnection) -> SiteResult<i64> {
    Ok(sqlx::query_scalar("SELECT count(*) FROM sitestatistic")
        .fetch_one(conn)
        .await?)
}

/// 记录一次站点访问成功（Python `success`）。`seconds` 为本次耗时（0 记作 1），`None` 表示不计耗时；
/// 耗时表只保留最近十次（按时间文本倒序），平均值沿用 Python 的算法（除数为截断前的条数）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn record_success(
    conn: &mut PgConnection,
    domain: &str,
    seconds: Option<i64>,
    now: &str,
) -> SiteResult<()> {
    let one = |s: i64| if s == 0 { 1 } else { s };
    if let Some(sta) = statistic_by_domain(conn, domain).await? {
        {
            let mut note: Map<String, Value> = match &sta.note {
                Some(Value::Object(map)) => map.clone(),
                _ => Map::new(),
            };
            let mut avg_seconds = None;
            if let Some(seconds) = seconds {
                note.insert(now.to_owned(), Value::from(one(seconds)));
                let avg_times = i64::try_from(note.len()).unwrap_or(i64::MAX);
                if avg_times > 10 {
                    let mut items: Vec<(String, Value)> = note.into_iter().collect();
                    items.sort_by(|a, b| b.0.cmp(&a.0));
                    items.truncate(10);
                    note = items.into_iter().collect();
                }
                let total: f64 = note.values().filter_map(Value::as_f64).sum();
                #[allow(clippy::cast_precision_loss, clippy::cast_possible_truncation)]
                let avg = (total / avg_times as f64).floor() as i64;
                avg_seconds = Some(avg);
            }
            let seconds_value = match avg_seconds {
                Some(avg) if avg != 0 => Some(avg),
                _ => sta.seconds,
            };
            sqlx::query(
                "UPDATE sitestatistic SET success = $1, seconds = $2, lst_state = 0, \
                 lst_mod_date = $3, note = $4::json WHERE id = $5",
            )
            .bind(sta.success.unwrap_or(0) + 1)
            .bind(seconds_value)
            .bind(now)
            .bind(json_text(&Value::Object(note)))
            .bind(sta.id)
            .execute(conn)
            .await?;
        }
    } else {
        {
            let note = match seconds {
                Some(s) => {
                    let mut map = Map::new();
                    map.insert(now.to_owned(), Value::from(one(s)));
                    Value::Object(map)
                }
                None => Value::Object(Map::new()),
            };
            sqlx::query(
                "INSERT INTO sitestatistic (domain, success, fail, seconds, lst_state, lst_mod_date, note) \
                 VALUES ($1, 1, 0, $2, 0, $3, $4::json)",
            )
            .bind(domain)
            .bind(seconds.map_or(1, one))
            .bind(now)
            .bind(json_text(&note))
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

/// 记录一次站点访问失败（Python `fail`）。
///
/// # Errors
///
/// 数据库错误或 JSON 列无法解析。
pub async fn record_fail(conn: &mut PgConnection, domain: &str, now: &str) -> SiteResult<()> {
    match statistic_by_domain(conn, domain).await? {
        Some(sta) => {
            sqlx::query(
                "UPDATE sitestatistic SET fail = $1, lst_state = 1, lst_mod_date = $2 WHERE id = $3",
            )
            .bind(sta.fail.unwrap_or(0) + 1)
            .bind(now)
            .bind(sta.id)
            .execute(conn)
            .await?;
        }
        None => {
            sqlx::query(
                "INSERT INTO sitestatistic (domain, success, fail, lst_state, lst_mod_date) \
                 VALUES ($1, 0, 1, 1, $2)",
            )
            .bind(domain)
            .bind(now)
            .execute(conn)
            .await?;
        }
    }
    Ok(())
}

/// 清空站点统计（Python `SiteStatistic.reset`）。
///
/// # Errors
///
/// 数据库错误。
pub async fn reset_statistics(conn: &mut PgConnection) -> SiteResult<()> {
    sqlx::query("DELETE FROM sitestatistic")
        .execute(conn)
        .await?;
    Ok(())
}

/// 读取行的辅助（供测试比对用的列文本）。
#[doc(hidden)]
pub fn row_text(row: &sqlx::postgres::PgRow, name: &str) -> Option<String> {
    row.try_get::<Option<String>, _>(name).ok().flatten()
}
