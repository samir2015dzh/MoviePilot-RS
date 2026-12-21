//! 四张站点表的行模型与接口投影（Python `app/db/models/site*.py`、`app/application/site/contract.py` 的
//! 快照，以及 `app/schemas/site.py` 的 `Site`、`SiteStatistic`、`SiteUserData`）。
//!
//! JSON 列（`note`、`seeding_info`、`message_unread_contents`）按 `::text` 读出后解析；写入时用与
//! `SQLAlchemy` `JSON` 列相同的 `json.dumps` 文本（[`mp_core::pyjson::dumps_default`]）。

use serde_json::{Map, Value, json};
use sqlx::Row;
use sqlx::postgres::PgRow;

use crate::error::{SiteError, SiteResult};

/// `site` 表的一行（Python `SiteSnapshot`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SiteRecord {
    /// 主键
    pub id: i64,
    /// 站点名
    pub name: String,
    /// 站点键（规范域名）
    pub domain: Option<String>,
    /// 站点地址
    pub url: String,
    /// 优先级（越小越靠前）
    pub pri: Option<i64>,
    /// RSS 地址
    pub rss: Option<String>,
    /// Cookie
    pub cookie: Option<String>,
    /// User-Agent
    pub ua: Option<String>,
    /// API 密钥
    pub apikey: Option<String>,
    /// 令牌
    pub token: Option<String>,
    /// 是否使用代理
    pub proxy: Option<i64>,
    /// 过滤规则
    pub filter: Option<String>,
    /// 是否渲染
    pub render: Option<i64>,
    /// 是否公开站点
    pub public: Option<i64>,
    /// 附加信息（JSON；`None` 为 SQL `NULL`）
    pub note: Option<Value>,
    /// 流控统计窗口（秒）
    pub limit_interval: Option<i64>,
    /// 窗口内最大请求数
    pub limit_count: Option<i64>,
    /// 相邻请求最小间隔（秒）
    pub limit_seconds: Option<i64>,
    /// 超时秒数
    pub timeout: Option<i64>,
    /// 是否启用
    pub is_active: Option<bool>,
    /// 最后修改时间文本
    pub lst_mod_date: Option<String>,
    /// 下载器
    pub downloader: Option<String>,
}

/// 读 `site` 表的列清单（JSON 列转成文本）。
pub(crate) const SITE_COLUMNS: &str = "id, name, domain, url, pri, rss, cookie, ua, apikey, token, proxy, \
     filter, render, public, note::text AS note, limit_interval, limit_count, limit_seconds, timeout, \
     is_active, lst_mod_date, downloader";

fn int(row: &PgRow, name: &str) -> SiteResult<Option<i64>> {
    Ok(row.try_get::<Option<i32>, _>(name)?.map(i64::from))
}

pub(crate) fn json_column(row: &PgRow, name: &str) -> SiteResult<Option<Value>> {
    row.try_get::<Option<String>, _>(name)?
        .map(|text| serde_json::from_str(&text).map_err(|e| SiteError::Json(e.to_string())))
        .transpose()
}

impl SiteRecord {
    /// 从按 [`SITE_COLUMNS`] 读出的行构造。
    pub(crate) fn from_row(row: &PgRow) -> SiteResult<Self> {
        Ok(Self {
            id: i64::from(row.try_get::<i32, _>("id")?),
            name: row.try_get("name")?,
            domain: row.try_get("domain")?,
            url: row.try_get("url")?,
            pri: int(row, "pri")?,
            rss: row.try_get("rss")?,
            cookie: row.try_get("cookie")?,
            ua: row.try_get("ua")?,
            apikey: row.try_get("apikey")?,
            token: row.try_get("token")?,
            proxy: int(row, "proxy")?,
            filter: row.try_get("filter")?,
            render: int(row, "render")?,
            public: int(row, "public")?,
            note: json_column(row, "note")?,
            limit_interval: int(row, "limit_interval")?,
            limit_count: int(row, "limit_count")?,
            limit_seconds: int(row, "limit_seconds")?,
            timeout: int(row, "timeout")?,
            is_active: row.try_get("is_active")?,
            lst_mod_date: row.try_get("lst_mod_date")?,
            downloader: row.try_get("downloader")?,
        })
    }

    /// pydantic `Site` 的完整投影（字段顺序同 `app/schemas/site.py`，不含 `lst_mod_date`）。
    #[must_use]
    pub fn to_schema(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "domain": self.domain,
            "url": self.url,
            "pri": self.pri,
            "rss": self.rss,
            "cookie": self.cookie,
            "ua": self.ua,
            "apikey": self.apikey,
            "token": self.token,
            "proxy": self.proxy,
            "filter": self.filter,
            "render": self.render,
            "public": self.public,
            "note": self.note.clone().unwrap_or(Value::Null),
            "timeout": self.timeout,
            "limit_interval": self.limit_interval,
            "limit_count": self.limit_count,
            "limit_seconds": self.limit_seconds,
            "is_active": self.is_active,
            "downloader": self.downloader,
        })
    }

    /// 普通登录用户可读的站点（Python `_project_agent_site(site, include_secrets=False)`）：
    /// 不含 `rss`、`cookie`、`apikey`、`token`。
    #[must_use]
    pub fn to_readable(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "domain": self.domain,
            "url": self.url,
            "pri": self.pri,
            "is_active": self.is_active,
            "downloader": self.downloader,
            "ua": self.ua,
            "proxy": self.proxy,
            "filter": self.filter,
            "render": self.render,
            "public": self.public,
            "note": self.note.clone().unwrap_or(Value::Null),
            "limit_interval": self.limit_interval,
            "limit_count": self.limit_count,
            "limit_seconds": self.limit_seconds,
            "timeout": self.timeout,
        })
    }
}

/// `siteuserdata` 表的一行（Python `SiteUserDataSnapshot`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SiteUserDataRecord {
    /// 主键
    pub id: i64,
    /// 站点域名
    pub domain: Option<String>,
    /// 站点名称
    pub name: Option<String>,
    /// 用户名
    pub username: Option<String>,
    /// 用户 ID
    pub userid: Option<String>,
    /// 用户等级
    pub user_level: Option<String>,
    /// 加入时间
    pub join_at: Option<String>,
    /// 积分
    pub bonus: Option<f64>,
    /// 上传量
    pub upload: Option<f64>,
    /// 下载量
    pub download: Option<f64>,
    /// 分享率
    pub ratio: Option<f64>,
    /// 做种数
    pub seeding: Option<f64>,
    /// 下载数
    pub leeching: Option<f64>,
    /// 做种体积
    pub seeding_size: Option<f64>,
    /// 下载体积
    pub leeching_size: Option<f64>,
    /// 做种明细
    pub seeding_info: Option<Value>,
    /// 未读消息数
    pub message_unread: Option<i64>,
    /// 未读消息内容
    pub message_unread_contents: Option<Value>,
    /// 错误信息
    pub err_msg: Option<String>,
    /// 更新日期
    pub updated_day: Option<String>,
    /// 更新时间
    pub updated_time: Option<String>,
}

/// 读 `siteuserdata` 表的列清单。
pub(crate) const USERDATA_COLUMNS: &str = "id, domain, name, username, userid, user_level, join_at, bonus, \
     upload, download, ratio, seeding, leeching, seeding_size, leeching_size, \
     seeding_info::text AS seeding_info, message_unread, \
     message_unread_contents::text AS message_unread_contents, err_msg, updated_day, updated_time";

impl SiteUserDataRecord {
    pub(crate) fn from_row(row: &PgRow) -> SiteResult<Self> {
        Ok(Self {
            id: i64::from(row.try_get::<i32, _>("id")?),
            domain: row.try_get("domain")?,
            name: row.try_get("name")?,
            username: row.try_get("username")?,
            userid: row.try_get("userid")?,
            user_level: row.try_get("user_level")?,
            join_at: row.try_get("join_at")?,
            bonus: row.try_get("bonus")?,
            upload: row.try_get("upload")?,
            download: row.try_get("download")?,
            ratio: row.try_get("ratio")?,
            seeding: row.try_get("seeding")?,
            leeching: row.try_get("leeching")?,
            seeding_size: row.try_get("seeding_size")?,
            leeching_size: row.try_get("leeching_size")?,
            seeding_info: json_column(row, "seeding_info")?,
            message_unread: int(row, "message_unread")?,
            message_unread_contents: json_column(row, "message_unread_contents")?,
            err_msg: row.try_get("err_msg")?,
            updated_day: row.try_get("updated_day")?,
            updated_time: row.try_get("updated_time")?,
        })
    }

    /// pydantic `SiteUserData` 的投影：流量与计数字段按 `Optional[int]` 校验（浮点必须是整数值），
    /// 做种明细为二元整数组，未读消息为三元或四元可空字符串组。
    ///
    /// # Errors
    ///
    /// 列值不能通过 pydantic 校验（Python 抛出 `ValidationError`，接口返回 500）。
    pub fn to_schema(&self) -> SiteResult<Value> {
        Ok(json!({
            "domain": self.domain,
            "name": self.name,
            "username": self.username,
            "userid": self.userid,
            "user_level": self.user_level,
            "join_at": self.join_at,
            "bonus": float_field(self.bonus),
            "upload": int_field("upload", self.upload)?,
            "download": int_field("download", self.download)?,
            "ratio": float_field(self.ratio),
            "seeding": int_field("seeding", self.seeding)?,
            "leeching": int_field("leeching", self.leeching)?,
            "seeding_size": int_field("seeding_size", self.seeding_size)?,
            "leeching_size": int_field("leeching_size", self.leeching_size)?,
            "seeding_info": seeding_info(self.seeding_info.as_ref())?,
            "message_unread": self.message_unread,
            "message_unread_contents": unread_contents(self.message_unread_contents.as_ref())?,
            "err_msg": self.err_msg,
            "updated_day": self.updated_day,
            "updated_time": self.updated_time,
        }))
    }
}

fn float_field(value: Option<f64>) -> Value {
    value.map_or(Value::Null, |f| {
        serde_json::Number::from_f64(f).map_or(Value::Null, Value::Number)
    })
}

#[allow(clippy::cast_possible_truncation)]
fn int_field(name: &str, value: Option<f64>) -> SiteResult<Value> {
    match value {
        None => Ok(Value::Null),
        Some(f) if f.is_finite() && f.fract() == 0.0 && f.abs() < 9.2e18 => Ok(json!(f as i64)),
        Some(_) => Err(SiteError::Validation(format!("{name}: int_from_float"))),
    }
}

/// pydantic 宽松整数（JSON 元素）。
fn lax_int(value: &Value) -> Option<i64> {
    match value {
        Value::Bool(b) => Some(i64::from(*b)),
        Value::Number(n) => n.as_i64().or_else(|| {
            let f = n.as_f64()?;
            #[allow(clippy::cast_possible_truncation)]
            (f.is_finite() && f.fract() == 0.0 && f.abs() < 9.2e18).then_some(f as i64)
        }),
        Value::String(s) => {
            let t = s.trim();
            t.parse::<i64>().ok().or_else(|| {
                let (i, frac) = t.split_once('.')?;
                (!frac.is_empty() && frac.bytes().all(|b| b == b'0'))
                    .then(|| i.parse::<i64>().ok())
                    .flatten()
            })
        }
        _ => None,
    }
}

fn seeding_info(value: Option<&Value>) -> SiteResult<Value> {
    let Some(value) = value else {
        return Ok(Value::Null);
    };
    let Value::Array(items) = value else {
        return match value {
            Value::Null => Ok(Value::Null),
            _ => Err(SiteError::Validation("seeding_info: list_type".to_owned())),
        };
    };
    items
        .iter()
        .map(|item| match item {
            Value::Array(pair) if pair.len() == 2 => {
                let a = lax_int(&pair[0]);
                let b = lax_int(&pair[1]);
                match (a, b) {
                    (Some(a), Some(b)) => Ok(json!([a, b])),
                    _ => Err(SiteError::Validation("seeding_info: int".to_owned())),
                }
            }
            _ => Err(SiteError::Validation("seeding_info: tuple".to_owned())),
        })
        .collect::<SiteResult<Vec<_>>>()
        .map(Value::Array)
}

fn unread_contents(value: Option<&Value>) -> SiteResult<Value> {
    let Some(value) = value else {
        return Ok(Value::Null);
    };
    let Value::Array(items) = value else {
        return match value {
            Value::Null => Ok(Value::Null),
            _ => Err(SiteError::Validation(
                "message_unread_contents: list_type".to_owned(),
            )),
        };
    };
    items
        .iter()
        .map(|item| match item {
            Value::Array(parts)
                if matches!(parts.len(), 3 | 4)
                    && parts.iter().all(|p| p.is_null() || p.is_string()) =>
            {
                Ok(item.clone())
            }
            _ => Err(SiteError::Validation(
                "message_unread_contents: tuple".to_owned(),
            )),
        })
        .collect::<SiteResult<Vec<_>>>()
        .map(Value::Array)
}

/// `siteicon` 表的一行。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SiteIconRecord {
    /// 主键
    pub id: i64,
    /// 站点名称
    pub name: String,
    /// 域名键
    pub domain: Option<String>,
    /// 图标地址
    pub url: String,
    /// 图标 Base64（含 `data:` 前缀）
    pub base64: Option<String>,
}

impl SiteIconRecord {
    pub(crate) fn from_row(row: &PgRow) -> SiteResult<Self> {
        Ok(Self {
            id: i64::from(row.try_get::<i32, _>("id")?),
            name: row.try_get("name")?,
            domain: row.try_get("domain")?,
            url: row.try_get("url")?,
            base64: row.try_get("base64")?,
        })
    }

    /// `SiteIconData`：有 Base64 时取 Base64，否则取地址。
    #[must_use]
    pub fn icon(&self) -> &str {
        match self.base64.as_deref() {
            Some(b) if !b.is_empty() => b,
            _ => &self.url,
        }
    }
}

/// `sitestatistic` 表的一行。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SiteStatisticRecord {
    /// 主键
    pub id: i64,
    /// 域名键
    pub domain: Option<String>,
    /// 成功次数
    pub success: Option<i64>,
    /// 失败次数
    pub fail: Option<i64>,
    /// 平均耗时（秒）
    pub seconds: Option<i64>,
    /// 最后一次访问状态：0 成功、1 失败
    pub lst_state: Option<i64>,
    /// 最后访问时间文本
    pub lst_mod_date: Option<String>,
    /// 最近十次耗时（时间文本 → 秒）
    pub note: Option<Value>,
}

/// 读 `sitestatistic` 表的列清单。
pub(crate) const STATISTIC_COLUMNS: &str =
    "id, domain, success, fail, seconds, lst_state, lst_mod_date, note::text AS note";

impl SiteStatisticRecord {
    pub(crate) fn from_row(row: &PgRow) -> SiteResult<Self> {
        Ok(Self {
            id: i64::from(row.try_get::<i32, _>("id")?),
            domain: row.try_get("domain")?,
            success: int(row, "success")?,
            fail: int(row, "fail")?,
            seconds: int(row, "seconds")?,
            lst_state: int(row, "lst_state")?,
            lst_mod_date: row.try_get("lst_mod_date")?,
            note: json_column(row, "note")?,
        })
    }

    /// pydantic `SiteStatistic` 的投影（`note` 按 `Dict[str, int]` 校验）。
    ///
    /// # Errors
    ///
    /// `note` 不是字符串到整数的映射。
    pub fn to_schema(&self) -> SiteResult<Value> {
        let note = match &self.note {
            None | Some(Value::Null) => Value::Null,
            Some(Value::Object(map)) => {
                let mut out = Map::new();
                for (key, value) in map {
                    let n = lax_int(value)
                        .ok_or_else(|| SiteError::Validation(format!("note.{key}: int")))?;
                    out.insert(key.clone(), json!(n));
                }
                Value::Object(out)
            }
            Some(_) => return Err(SiteError::Validation("note: dict_type".to_owned())),
        };
        Ok(json!({
            "domain": self.domain,
            "success": self.success,
            "fail": self.fail,
            "seconds": self.seconds,
            "lst_state": self.lst_state,
            "lst_mod_date": self.lst_mod_date,
            "note": note,
        }))
    }

    /// 未命中时的空统计（Python `SiteStatistic(domain=domain)`）。
    #[must_use]
    pub fn empty_schema(domain: &str) -> Value {
        json!({
            "domain": domain,
            "success": 0,
            "fail": 0,
            "seconds": 0,
            "lst_state": 0,
            "lst_mod_date": null,
            "note": null,
        })
    }
}
