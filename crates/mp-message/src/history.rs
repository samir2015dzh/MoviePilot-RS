//! 消息历史（`message` 表，Python `app/db/oper/message.py`、`app/db/models/message.py`）。

use serde_json::{Map, Value, json};
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Row};

use crate::message::Message;

type DbResult<T> = Result<T, sqlx::Error>;

/// 读取者的可见范围（`MessageViewer`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Viewer {
    /// 超级管理员：全部记录。
    Superuser,
    /// 普通用户：发给全部用户的通知与本人的记录。
    User {
        /// 本人标识；为空时没有本人记录。
        userid: String,
        /// 发送范围为全部用户的消息类型。
        public_types: Vec<String>,
    },
}

/// 通知中心的清理水位，均为登记时间文本；`None` 表示没有清理过。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClearBefore {
    /// 全部通知。
    pub all: Option<String>,
    /// 没有图片的系统通知。
    pub system: Option<String>,
    /// 带图片的媒体通知。
    pub media: Option<String>,
}

/// 写入一条消息记录（`MessageOper.add(**message.model_dump())`）；`reg_time` 为登记时间。
///
/// # Errors
///
/// 数据库写入失败。
pub async fn add(pool: &PgPool, message: &Message, reg_time: &str) -> DbResult<()> {
    let action = message
        .action
        .map(|action| i32::try_from(action).unwrap_or(1));
    sqlx::query(
        "INSERT INTO message (channel, source, mtype, title, text, image, poster, link, userid, reg_time, action, note) \
         VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, '{}'::json)",
    )
    .bind(message.channel.as_deref().unwrap_or_default())
    .bind(message.source.as_deref())
    .bind(message.mtype.as_deref().unwrap_or_default())
    .bind(message.title.as_deref())
    .bind(message.text.as_deref())
    .bind(message.image.as_deref())
    .bind(message.poster.as_deref())
    .bind(message.link.as_deref())
    .bind(match &message.userid {
        Value::Null => None,
        other => Some(mp_media::text::py_str(other)),
    })
    .bind(reg_time)
    .bind(action)
    .execute(pool)
    .await?;
    Ok(())
}

/// 该来源标识是否已有记录（`exists_by_source`）。
///
/// # Errors
///
/// 数据库读取失败。
pub async fn exists_by_source(pool: &PgPool, source: &str) -> DbResult<bool> {
    let found: Option<i32> = sqlx::query_scalar("SELECT 1 FROM message WHERE source = $1 LIMIT 1")
        .bind(source)
        .fetch_optional(pool)
        .await?;
    Ok(found.is_some())
}

fn item(row: &PgRow) -> DbResult<Value> {
    let text = |name: &str| row.try_get::<Option<String>, _>(name).map(Value::from);
    let note = row
        .try_get::<Option<String>, _>("note")?
        .and_then(|note| serde_json::from_str(&note).ok())
        .unwrap_or(Value::Null);
    let mut out = Map::new();
    out.insert("id".into(), json!(row.try_get::<i32, _>("id")?));
    for name in [
        "channel", "source", "mtype", "title", "text", "image", "poster", "link", "userid",
        "reg_time",
    ] {
        out.insert(name.into(), text(name)?);
    }
    out.insert(
        "action".into(),
        json!(row.try_get::<Option<i32>, _>("action")?),
    );
    out.insert("note".into(), note);
    Ok(Value::Object(out))
}

/// 按登记时间与主键倒序分页读取；`clear` 不为空时只取清理水位之后发送的通知。
///
/// 普通用户看不到写明发给其他人的记录，即使该类消息的范围是全部用户（Python 只按消息类型放行）。
///
/// # Errors
///
/// 数据库读取失败。
pub async fn page(
    pool: &PgPool,
    viewer: &Viewer,
    clear: Option<&ClearBefore>,
    page: i64,
    count: i64,
) -> DbResult<Vec<Value>> {
    let (restricted, userid, types) = match viewer {
        Viewer::Superuser => (false, "", &[][..]),
        Viewer::User {
            userid,
            public_types,
        } => (true, userid.as_str(), public_types.as_slice()),
    };
    let none = ClearBefore::default();
    let clear_values = clear.unwrap_or(&none);
    let rows = sqlx::query(
        "SELECT id, channel, source, mtype, title, text, image, poster, link, userid, reg_time, action, note::text AS note \
         FROM message \
         WHERE (NOT $1 OR (mtype = ANY($2) AND COALESCE(userid, '') IN ('', $3)) OR ($3 <> '' AND userid = $3)) \
           AND (NOT $4 OR action = 1) \
           AND ($5::text IS NULL OR reg_time > $5) \
           AND ($6::text IS NULL OR COALESCE(image, '') <> '' OR reg_time > $6) \
           AND ($7::text IS NULL OR COALESCE(image, '') = '' OR reg_time > $7) \
         ORDER BY reg_time DESC, id DESC LIMIT $8 OFFSET $9",
    )
    .bind(restricted)
    .bind(types)
    .bind(userid)
    .bind(clear.is_some())
    .bind(clear_values.all.as_deref())
    .bind(clear_values.system.as_deref())
    .bind(clear_values.media.as_deref())
    .bind(count)
    .bind(page.saturating_sub(1).saturating_mul(count))
    .fetch_all(pool)
    .await?;
    rows.iter().map(item).collect()
}
