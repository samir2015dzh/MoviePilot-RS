//! 接口按业务操作核对网页账号的权限（官方 b2c7371a1，2026-12-27）。
//!
//! [`crate::registry::Guard`] 只分“登录、有管理权限、超级管理员”几档；这里再按账号在“用户管理”里开通的功能细分，与前端隐藏
//! 入口用的是同一套开关，个人 MCP 密钥也按它判断（[`mp_authorization::web`]）。通知渠道成员的内部账号另有授权，不在此列。

use axum::extract::FromRequestParts as _;
use axum::http::request::Parts;
use mp_auth::store::{self, UserRecord};
use mp_auth::token::TokenPayload;
use mp_authorization::authorize_web_operation;

use crate::AppState;
use crate::extract::{CurrentActiveUser, NarrowedIdentity};
use crate::registry::{Guard, RouteSpec};
use crate::response::ApiError;

/// 接口对应的业务操作，满足任一即可。
///
/// 列了两个操作的，是别的页面也要用：手动整理要搜索媒体、选季与剧集组，站点设置要选下载器，编辑订阅和搜索资源要选站点
/// （这两处不返回站点凭据）。
const OPERATIONS: &[(&[&str], &[&str])] = &[
    (
        &["download.add"],
        &["POST /download/", "POST /download/add"],
    ),
    (
        &["download.clients", "site.get"],
        &["GET /download/clients"],
    ),
    (&["download.paths"], &["GET /download/paths"]),
    (
        &["download.manage"],
        &[
            "GET /download/start/{hashString}",
            "GET /download/stop/{hashString}",
            "DELETE /download/{hashString}",
            "PATCH /download/{hashString}",
            "POST /download/{hashString}/classify-source",
        ],
    ),
    (&["download.history.delete"], &["DELETE /history/download"]),
    (&["download.history.list"], &["GET /history/download"]),
    (
        &["transfer.history.delete"],
        &[
            "DELETE /history/transfer",
            "POST /history/transfer/{history_id}/cleanup-resolved",
            "POST /history/transfer/{history_id}/discard-corrupt",
        ],
    ),
    (&["transfer.history"], &["GET /history/transfer"]),
    (
        &["transfer.history.replan"],
        &["POST /history/transfer/{history_id}/replan"],
    ),
    (
        &["media.episode_group.seasons", "media.select"],
        &["GET /media/group/seasons/{episode_group}"],
    ),
    (
        &["media.episode_groups", "media.select"],
        &["GET /media/groups/{tmdbid}"],
    ),
    (&["media.recognize"], &["GET /media/recognize"]),
    (&["media.recognize_file"], &["GET /media/recognize_file"]),
    (&["media.scrape"], &["POST /media/scrape/{storage}"]),
    (
        &["media.search", "media.person.search", "media.select"],
        &["GET /media/search"],
    ),
    (&["media.seasons", "media.select"], &["GET /media/seasons"]),
    (&["media.sources", "media.select"], &["GET /media/source"]),
    (&["media.detail"], &["GET /media/{media_id}"]),
    (&["filter.builtin"], &["GET /rule/builtin"]),
    (&["filter.custom"], &["GET /rule/custom"]),
    (&["filter.groups"], &["GET /rule/groups"]),
    (
        &["search.results"],
        &["GET /search/last", "GET /search/last/context"],
    ),
    (
        &["search.torrents"],
        &[
            "GET /search/media/{media_id}",
            "GET /search/media/{media_id}/stream",
        ],
    ),
    (
        &["search.title"],
        &["GET /search/title", "GET /search/title/stream"],
    ),
    (
        &["site.get"],
        &[
            "GET /site/",
            "GET /site/domain/{site_url}",
            "GET /site/{site_id}",
        ],
    ),
    (&["site.add"], &["POST /site/"]),
    (&["site.update"], &["PUT /site/"]),
    (
        &["site.list"],
        &["GET /site/agent", "GET /site/icon/{site_id}"],
    ),
    (&["site.category"], &["GET /site/category/{site_id}"]),
    (&["site.cookie.set"], &["POST /site/cookie/{site_id}/set"]),
    (
        &["site.searchable", "search.torrents"],
        &["GET /site/media/{media_type}"],
    ),
    (&["site.priorities.update"], &["POST /site/priorities"]),
    (&["site.resource"], &["GET /site/resource/{site_id}"]),
    (&["site.rss", "subscription.list"], &["GET /site/rss"]),
    (&["site.statistics"], &["GET /site/statistic"]),
    (&["site.statistic"], &["GET /site/statistic/{site_url}"]),
    (&["site.test"], &["GET /site/test/{site_id}"]),
    (&["site.userdata.latest"], &["GET /site/userdata/latest"]),
    (&["site.userdata"], &["GET /site/userdata/{site_id}"]),
    (
        &["site.userdata.refresh"],
        &["POST /site/userdata/{site_id}"],
    ),
    (&["site.delete"], &["DELETE /site/{site_id}"]),
    (
        &["storage.list"],
        &[
            "POST /storage/agent/list",
            "POST /storage/download",
            "POST /storage/image",
            "POST /storage/list",
        ],
    ),
    (&["storage.delete"], &["POST /storage/delete"]),
    (&["storage.settings"], &["GET /storage/directories"]),
    (&["storage.mkdir"], &["POST /storage/mkdir"]),
    (&["storage.rename"], &["POST /storage/rename"]),
    (
        &["subscription.list"],
        &["GET /subscribe/", "GET /subscribe/page"],
    ),
    (&["subscription.add"], &["POST /subscribe/"]),
    (&["subscription.update"], &["PUT /subscribe/"]),
    (
        &["subscription.execution.list"],
        &["GET /subscribe/execution/batches"],
    ),
    (
        &["subscription.execution.get"],
        &["GET /subscribe/execution/batches/{batch_id}"],
    ),
    (
        &["subscription.execution.cancel"],
        &["PUT /subscribe/execution/batches/{batch_id}/cancel"],
    ),
    (
        &["subscription.files"],
        &["GET /subscribe/files/{subscribe_id}"],
    ),
    (
        &["subscription.history.delete"],
        &["DELETE /subscribe/history/{history_id}"],
    ),
    (
        &["subscription.history"],
        &["GET /subscribe/history/{mtype}"],
    ),
    (
        &["subscription.delete_by_media"],
        &["DELETE /subscribe/media/{media_id}"],
    ),
    (&["subscription.find"], &["GET /subscribe/media/{media_id}"]),
    (
        &["subscription.reset"],
        &[
            "GET /subscribe/reset/{subid}",
            "POST /subscribe/reset/{subid}",
        ],
    ),
    (
        &["subscription.search"],
        &[
            "GET /subscribe/search",
            "POST /subscribe/search",
            "GET /subscribe/search/{subscribe_id}",
            "POST /subscribe/search/{subscribe_id}",
        ],
    ),
    (
        &["subscription.status.update"],
        &["PUT /subscribe/status/{subid}"],
    ),
    (
        &["subscription.user.list"],
        &["GET /subscribe/user/{username}"],
    ),
    (
        &["subscription.delete"],
        &["DELETE /subscribe/{subscribe_id}"],
    ),
    (&["subscription.get"], &["GET /subscribe/{subscribe_id}"]),
    (
        &["media.episode_schedule"],
        &["GET /tmdb/{tmdbid}/{season}"],
    ),
    (&["transfer.ai_queue.list"], &["GET /transfer/ai-queue"]),
    (
        &["transfer.ai_queue.claim"],
        &["POST /transfer/ai-queue/{history_id}/claim"],
    ),
    (
        &["transfer.ai_queue.resolve"],
        &["POST /transfer/ai-queue/{history_id}/resolve"],
    ),
    (
        &["transfer.episode_format.recommend"],
        &["POST /transfer/episode-format/recommend"],
    ),
    (
        &["transfer.manual_history", "transfer.file"],
        &["POST /transfer/manual", "POST /transfer/manual/history"],
    ),
    (
        &["transfer.target_path", "transfer.file"],
        &["POST /transfer/manual/target-path"],
    ),
    (
        &["transfer.name"],
        &["GET /transfer/name", "GET /transfer/name/preview"],
    ),
    (
        &["transfer.queue.delete"],
        &["DELETE /transfer/queue", "DELETE /transfer/queue/all"],
    ),
    (
        &["transfer.queue"],
        &["GET /transfer/queue", "GET /transfer/queue/page"],
    ),
    (
        &["transfer.manual_reviews"],
        &["GET /transfer/tasks/manual-reviews"],
    ),
    (
        &["transfer.manual_review"],
        &["GET /transfer/tasks/{task_id}/manual-review"],
    ),
    (
        &["transfer.manual_review.resolve"],
        &[
            "POST /transfer/tasks/{task_id}/manual-review",
            "POST /transfer/tasks/{task_id}/manual-review/discard",
        ],
    ),
];

/// 只给超级管理员用的接口：会让服务器访问内网地址，或返回系统配置。
const ADMINISTRATION: &[&str] = &[
    "GET /site/auth",
    "GET /system/moduletest/{moduleid}",
    "GET /system/nettest",
    "GET /system/nettest/targets",
    "GET /system/ruletest",
];

/// 接口要核对的权限。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Operations(&'static [&'static str]),
    Administrator,
}

fn access(spec: &RouteSpec) -> Option<Access> {
    let same = |entry: &&str| {
        let (method, path) = entry.split_once(' ').unwrap_or_default();
        path == spec.path && method == spec.method.as_str()
    };
    if ADMINISTRATION.iter().any(same) {
        return Some(Access::Administrator);
    }
    let mut operations = OPERATIONS.iter();
    let found = operations.find(|(_, routes)| routes.iter().any(same));
    found.map(|(names, _)| Access::Operations(names))
}

fn denied() -> ApiError {
    ApiError::forbidden("用户权限不足")
}

/// 网页账号能否执行 `operation`；`media_type` 用来细分电影与电视剧订阅。
pub(crate) fn ensure(
    user: &UserRecord,
    operation: &str,
    media_type: Option<&str>,
) -> Result<(), ApiError> {
    if !user.is_local() {
        return Ok(());
    }
    let permissions = user.permissions.as_ref();
    authorize_web_operation(user.is_superuser, permissions, operation, media_type)
        .map_err(|_| denied())
}

/// 在鉴权之后核对接口需要的权限；`user` 为鉴权得到的账号，只核对令牌的接口在这里读取。
pub(crate) async fn check(
    spec: &RouteSpec,
    user: Option<&UserRecord>,
    parts: &mut Parts,
    state: &AppState,
) -> Result<(), ApiError> {
    let Some(access) = access(spec) else {
        return Ok(());
    };
    let loaded;
    let user = match user {
        Some(user) => user,
        None if spec.guard == Guard::ResourceToken => {
            loaded = resource_user(parts, state).await?;
            &loaded
        }
        None => {
            loaded = CurrentActiveUser::from_request_parts(parts, state).await?.0;
            &loaded
        }
    };
    match access {
        Access::Administrator if user.is_superuser => Ok(()),
        Access::Administrator => Err(denied()),
        Access::Operations(names) => {
            let allowed = names.iter().any(|name| ensure(user, name, None).is_ok());
            allowed.then_some(()).ok_or_else(denied)
        }
    }
}

/// 资源令牌对应的账号。
async fn resource_user(parts: &Parts, state: &AppState) -> Result<UserRecord, ApiError> {
    let id = parts
        .extensions
        .get::<TokenPayload>()
        .and_then(|payload| payload.sub);
    let service = state.auth()?;
    let found = match id {
        Some(id) => store::session_user(service.pool(), id).await?,
        None => None,
    };
    let mut user = found
        .filter(|user| user.is_active)
        .ok_or_else(|| ApiError::unauthorized("用户不存在或已禁用"))?;
    NarrowedIdentity::apply(parts, &mut user);
    Ok(user)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 表里的接口都登记过，操作都有权限要求；每个接口只列一次。
    #[test]
    fn rules_point_at_real_routes_and_operations() {
        let specs = crate::routes::specs();
        let listed = OPERATIONS.iter().flat_map(|(_, routes)| *routes);
        let mut seen = std::collections::HashSet::new();
        for entry in listed.chain(ADMINISTRATION) {
            let (method, path) = entry.split_once(' ').unwrap();
            let known = |spec: &&RouteSpec| spec.path == path && spec.method.as_str() == method;
            assert!(specs.iter().any(|spec| known(&spec)), "{entry}");
            assert!(seen.insert(entry), "{entry}");
        }
        for name in OPERATIONS.iter().flat_map(|(names, _)| *names) {
            assert!(mp_authorization::web_requirements(name).is_some(), "{name}");
        }
    }
}
