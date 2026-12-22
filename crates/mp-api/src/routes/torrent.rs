//! 种子缓存接口（工单 #69；Python `app/api/endpoints/torrent.py`），均需超级管理员。
//!
//! | 接口 | 说明 |
//! | --- | --- |
//! | `GET /torrent/cache` | 缓存统计、可选站点与明细（兼容分页，按标题包含与站点名筛选，`brief` 截短描述） |
//! | `DELETE /torrent/cache` | 清理首页与订阅两种缓存 |
//! | `DELETE /torrent/cache/{domain}/{torrent_hash}` | 删除一条缓存 |
//! | `POST /torrent/cache/refresh` | 按当前订阅模式刷新站点（系统配置 `RssSites`，未选时为全部） |
//! | `POST /torrent/cache/reidentify/{domain}/{torrent_hash}` | 重新识别一条缓存，成功后清除该资源的下载失败记录 |
//!
//! 刷新在独立任务上执行到底，客户端断开不会中断（Python 的同步处理函数同样如此）。

use std::collections::BTreeSet;

use axum::extract::{Path, State};
use axum::http::Method;
use axum::response::Response;
use axum::routing::{delete, get, post};
use mp_classify::pyval::casefold;
use mp_download::submission::DownloadContext;
use mp_download::submission::context::{backdrop_image, poster_image};
use mp_meta::{MediaType, MetaInfo};
use mp_rss::CacheKind;
use mp_rss::torrents::torrent_hash;
use serde_json::{Value, json};

use crate::AppState;
use crate::query::Param;
use crate::registry::{Ctx, Guard, Route, route};
use crate::response::{self, ApiError, resolve_pagination};
use crate::routes::transfer::{MEDIA_SOURCES, media_source};

/// 登记的路由。
pub fn routes() -> Vec<Route> {
    const LIST: &[Param] = &[
        Param::PAGE,
        Param::COUNT,
        Param::str("title"),
        Param::str("site"),
        Param::bool("brief"),
    ];
    const REIDENTIFY: &[Param] = &[
        Param::enumeration("media_source", MEDIA_SOURCES, media_source),
        Param::str("media_id"),
    ];
    let entry =
        |method, path, params, handler| route(method, path, Guard::Superuser, params, handler);
    vec![
        entry(Method::GET, "/torrent/cache", LIST, get(list)),
        entry(
            Method::DELETE,
            "/torrent/cache/{domain}/{torrent_hash}",
            &[],
            delete(remove),
        ),
        entry(Method::DELETE, "/torrent/cache", &[], delete(clear)),
        entry(Method::POST, "/torrent/cache/refresh", &[], post(refresh)),
        entry(
            Method::POST,
            "/torrent/cache/reidentify/{domain}/{torrent_hash}",
            REIDENTIFY,
            post(reidentify),
        ),
    ]
}

/// `GET /torrent/cache`。
async fn list(State(state): State<AppState>, ctx: Ctx) -> Result<Response, ApiError> {
    let chain = state.torrents_chain(&state.auth()?);
    // 与 Python 相同：这里只有 `rss` 模式读取订阅缓存，其余取值读取首页缓存。
    let kind = if chain.settings.subscribe_mode == "rss" {
        CacheKind::Rss
    } else {
        CacheKind::Spider
    };
    let snapshot = chain
        .torrents(kind)
        .await
        .map_err(|error| ApiError::internal(&error))?;
    let entries = || {
        snapshot
            .0
            .iter()
            .flat_map(|(domain, contexts)| contexts.iter().map(move |context| (domain, context)))
            .filter_map(|(domain, context)| Some((domain, context, context.torrent.as_ref()?)))
    };
    let site_names: BTreeSet<String> = entries()
        .filter_map(|(_, _, torrent)| torrent.site_name())
        .filter(|name| !name.is_empty())
        .collect();
    let text = |name: &str| ctx.query.str(name).filter(|value| !value.is_empty());
    let title = text("title").map(casefold);
    let site = text("site");
    let brief = ctx.query.bool("brief").unwrap_or(false);
    let mut matched: Vec<_> = entries()
        .filter(|(_, _, torrent)| {
            title
                .as_deref()
                .is_none_or(|title| casefold(&torrent.title().unwrap_or_default()).contains(title))
                && site.is_none_or(|site| torrent.site_name().as_deref() == Some(site))
        })
        .collect();
    let total = matched.len();
    if let Some((page, count)) = resolve_pagination(ctx.query.int("page"), ctx.query.int("count")) {
        let amount = |value: i64| usize::try_from(value).unwrap_or(0);
        matched = matched
            .into_iter()
            .skip(amount(page.saturating_sub(1).saturating_mul(count)))
            .take(amount(count))
            .collect();
    }
    let data: Vec<Value> = matched
        .into_iter()
        .map(|(domain, context, _)| item(domain, context, brief))
        .collect();
    Ok(response::ok(json!({
        "count": snapshot.count(),
        "sites": snapshot.0.len(),
        "data": data,
        "total": total,
        "site_names": site_names,
    })))
}

/// 一条缓存的展示字段。
fn item(domain: &str, context: &DownloadContext, brief: bool) -> Value {
    let torrent = context.torrent.clone().unwrap_or_default();
    let media = context.media.clone().unwrap_or_default();
    let description = torrent.description();
    let description = if brief {
        Some(description.unwrap_or_default().chars().take(200).collect())
    } else {
        description
    };
    let (source, id) = media.identity().unzip();
    let meta = |read: fn(&MetaInfo) -> String| context.meta.as_ref().map(read).unwrap_or_default();
    #[allow(clippy::cast_possible_truncation)]
    let size = torrent
        .get("size")
        .and_then(Value::as_f64)
        .map(|size| size as i64);
    json!({
        "hash": torrent_hash(&torrent),
        "domain": domain,
        "title": torrent.title(),
        "description": description,
        "size": size,
        "pubdate": torrent.str_field("pubdate"),
        "site_name": torrent.site_name(),
        "media_name": media.title(),
        "media_year": media.year(),
        "media_type": media.media_type().map(MediaType::as_str),
        "media_source": source,
        "media_id": id,
        "season_episode": meta(MetaInfo::season_episode),
        "resource_term": meta(MetaInfo::resource_term),
        "enclosure": torrent.enclosure(),
        "page_url": torrent.page_url(),
        "poster_path": poster_image(&media),
        "backdrop_path": backdrop_image(&media),
    })
}

/// `DELETE /torrent/cache/{domain}/{torrent_hash}`。
async fn remove(
    State(state): State<AppState>,
    Path((domain, hash)): Path<(String, String)>,
) -> Result<Response, ApiError> {
    let chain = state.torrents_chain(&state.auth()?);
    Ok(match chain.delete(&domain, &hash).await {
        Ok((success, message)) => response::reply(success, &message, Value::Null),
        Err(error) => response::fail(&format!("删除失败：{error}")),
    })
}

/// `DELETE /torrent/cache`。
async fn clear(State(state): State<AppState>) -> Result<Response, ApiError> {
    let chain = state.torrents_chain(&state.auth()?);
    Ok(match chain.clear().await {
        Ok(()) => response::reply(true, "种子缓存清理完成", Value::Null),
        Err(error) => response::fail(&format!("清理失败：{error}")),
    })
}

/// `POST /torrent/cache/refresh`。
async fn refresh(State(state): State<AppState>) -> Result<Response, ApiError> {
    let chain = state.torrents_chain(&state.auth()?);
    let result = tokio::spawn(async move { chain.refresh(None, &[], None).await })
        .await
        .unwrap_or_else(|error| Err(error.to_string()));
    Ok(match result {
        Ok(sites) => {
            let total: usize = sites.iter().map(|site| site.contexts.len()).sum();
            let message = format!(
                "缓存刷新完成，共刷新 {} 个站点，{total} 个种子",
                sites.len()
            );
            response::reply(true, &message, Value::Null)
        }
        Err(error) => response::fail(&format!("刷新失败：{error}")),
    })
}

/// `POST /torrent/cache/reidentify/{domain}/{torrent_hash}`。
async fn reidentify(
    State(state): State<AppState>,
    Path((domain, hash)): Path<(String, String)>,
    ctx: Ctx,
) -> Result<Response, ApiError> {
    let chain = state.torrents_chain(&state.auth()?);
    let result = chain
        .reidentify(
            &domain,
            &hash,
            ctx.query.str("media_source"),
            ctx.query.str("media_id"),
        )
        .await;
    Ok(match result {
        Ok((success, message, data)) => {
            response::reply(success, &message, data.unwrap_or(Value::Null))
        }
        Err(error) => response::fail(&format!("重新识别失败：{error}")),
    })
}
