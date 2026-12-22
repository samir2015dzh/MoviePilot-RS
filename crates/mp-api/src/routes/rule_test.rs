//! `GET /system/ruletest`：用标题试跑一个过滤规则组（工单 #90；Python `app/api/endpoints/system.py` 的 `ruletest`）。
//!
//! 试跑的种子只有标题与副标题，体积、做种数、发布时间与促销都是缺省值，因此限制体积、做种的规则按 0 判断（与 Python
//! 相同）。规则组语法或正则无效时，模块异常只进日志，接口返回“不符合过滤规则！”。

use axum::extract::State;
use axum::http::Method;
use axum::response::Response;
use axum::routing::get;
use mp_classify::execution::PolicySource;
use mp_download::submission::TorrentInfo;
use mp_recognize::MediaInfo;
use mp_search::ports::PgSearchConfig;
use mp_search::rules::RuleSet;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::media_schema;
use crate::query::Param;
use crate::recognize::MetaQuery;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError};
use crate::routes::rule::{RULE_GROUP_FIELDS, load_models};

/// 优先级的满分；规则链里越靠前的层级分数越高。
const TOP_PRIORITY: i64 = 100;

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const PARAMS: &[Param] = &[
        Param::required_str("title"),
        Param::required_str("rulegroup_name"),
        Param::str("subtitle"),
    ];
    vec![route(
        Method::GET,
        "/system/ruletest",
        Guard::Token,
        PARAMS,
        get(rule_test),
    )]
}

fn internal(error: impl std::fmt::Display) -> ApiError {
    ApiError::internal(&error)
}

fn schema_error(error: impl std::fmt::Display) -> ApiError {
    internal(format!("响应模型校验失败：{error}"))
}

fn torrent_json(torrent: &TorrentInfo) -> Result<Value, ApiError> {
    let dict = torrent.to_dict(jiff::Timestamp::now(), &jiff::tz::TimeZone::system());
    media_schema::torrent(dict).map_err(schema_error)
}

async fn rule_test(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let title = ctx.query.str("title").unwrap_or_default();
    let subtitle = ctx.query.str("subtitle");
    let name = ctx.query.str("rulegroup_name").unwrap_or_default();
    let service = state.auth()?;
    let recognizer = state.recognizer(&service);
    let mut meta = mp_meta::parse_metainfo(title, subtitle, None, &recognizer.parse_options());
    let mut torrent = TorrentInfo::from_dict(&Map::from_iter([
        ("title".to_owned(), json!(title)),
        (
            "description".to_owned(),
            json!(subtitle.unwrap_or_default()),
        ),
    ]));
    let group = load_models(&state, "UserFilterRuleGroups", RULE_GROUP_FIELDS)
        .await?
        .into_iter()
        .find(|group| group.get("name").and_then(Value::as_str) == Some(name))
        .map(|group| {
            let value = |field: &&str| group.get(*field).cloned().unwrap_or_default();
            RULE_GROUP_FIELDS
                .iter()
                .map(|field| ((*field).to_owned(), value(field)))
                .collect::<Map<_, _>>()
        });
    let found = group.is_some();
    let mut data = json!({
        "title": title,
        "subtitle": subtitle,
        "rulegroup_name": name,
        "rulegroup": group,
        "meta_info": media_schema::meta(&meta).map_err(schema_error)?,
        "media_info": null,
        "torrent_info": torrent_json(&torrent)?,
        "priority": null,
        "matched": false,
    });
    if !found {
        return Ok(response::reply(
            false,
            &format!("过滤规则组 {name} 不存在！"),
            data,
        ));
    }
    let media = recognizer
        .recognize_by_meta(&mut meta, MetaQuery::default())
        .await
        .map_err(internal)?;
    let Some(media) = media else {
        return Ok(response::reply(false, "未识别到媒体信息！", data));
    };
    data["media_info"] = media_schema::media(&media).map_err(schema_error)?;
    let Some(priority) = match_group(&state, name, &torrent, &media).await? else {
        return Ok(response::reply(false, "不符合过滤规则！", data));
    };
    torrent.set("pri_order", json!(priority));
    data["matched"] = json!(true);
    data["priority"] = json!(TOP_PRIORITY - priority + 1);
    data["torrent_info"] = torrent_json(&torrent)?;
    Ok(response::ok(data))
}

/// 用规则组筛选种子，返回命中的优先级；规则组不适用于该媒体时原样保留，优先级为 0。
async fn match_group(
    state: &AppState,
    name: &str,
    torrent: &TorrentInfo,
    media: &MediaInfo,
) -> Result<Option<i64>, ApiError> {
    let service = state.auth()?;
    let policy = state
        .classification(&service)
        .await?
        .runtime
        .active_policy();
    let rules = RuleSet::load(&PgSearchConfig(service.pool().clone()), policy)
        .await
        .map_err(internal)?;
    let options = state.recognizer(&service).parse_options();
    let kept = rules.filter(
        &[name.to_owned()],
        std::slice::from_ref(torrent),
        Some(media),
        &options,
    );
    Ok(match kept {
        Ok(None) => Some(0),
        Ok(Some(matches)) => matches.first().map(|(_, priority)| *priority),
        Err(error) => {
            tracing::error!("规则组 {name} 无法执行：{error}");
            None
        }
    })
}
