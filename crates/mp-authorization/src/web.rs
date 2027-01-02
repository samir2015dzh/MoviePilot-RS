//! 网页用户按权限可以执行的业务操作（Python `app/domain/authorization.py` 的 `WEB_OPERATION_REQUIREMENTS` 与
//! `authorize_web_operation`，工单 #95）。
//!
//! 个人 MCP API 密钥调用业务接口之前按它判断；接口自己的权限检查照常执行。

use mp_auth::permissions::has_web_permission;
use serde_json::Value;

/// 权限分类与可选的功能键。
type Requirement = (&'static str, Option<&'static str>);

/// 满足任一条件即可；空清单表示启用的账号都可以。没有列出的操作只允许超级管理员。
const REQUIREMENTS: &[(&[Requirement], &[&str])] = &[
    (&[], &["config.user.get", "config.public.get"]),
    (&[("search", None)], &["library.latest"]),
    (
        &[("search", None), ("subscribe", None)],
        &[
            "media.search",
            "media.person.search",
            "media.person.credits",
            "media.recognize",
            "media.episode_schedule",
            "media.detail",
            "media.sources",
            "media.episode_groups",
            "media.episode_group.seasons",
            "media.seasons",
            "library.exists",
        ],
    ),
    (
        &[
            ("search", None),
            ("subscribe", None),
            ("manage", Some("manage.filemanager")),
        ],
        &["media.recognize_file"],
    ),
    (
        &[("search", Some("search.resource"))],
        &["search.torrents", "search.results", "search.title"],
    ),
    (
        &[("search", Some("search.resource")), ("subscribe", None)],
        &[
            "download.add",
            "filter.builtin",
            "filter.custom",
            "filter.groups",
        ],
    ),
    (
        &[
            ("search", Some("search.resource")),
            ("subscribe", None),
            ("manage", Some("manage.downloading")),
        ],
        &[
            "download.clients",
            "download.paths",
            "download.tasks.active",
            "download.history.list",
        ],
    ),
    (
        &[
            ("search", Some("search.resource")),
            ("subscribe", None),
            ("manage", Some("manage.site")),
        ],
        &["site.list"],
    ),
    (
        &[("subscribe", None)],
        &[
            "subscription.add",
            "subscription.update",
            "subscription.search",
            "subscription.search_all",
            "subscription.list",
            "subscription.get",
            "subscription.find",
            "subscription.user.list",
            "subscription.history",
            "subscription.history.delete",
            "subscription.delete",
            "subscription.delete_by_media",
            "subscription.status.update",
            "subscription.reset",
            "subscription.files",
            "subscription.execution.list",
            "subscription.execution.get",
            "subscription.execution.cancel",
        ],
    ),
    (
        &[("manage", Some("manage.site"))],
        &[
            "site.add",
            "site.update",
            "site.delete",
            "site.userdata",
            "site.userdata.refresh",
            "site.userdata.latest",
            "site.cookie.update",
            "site.cookie.set",
            "site.priorities.update",
            "site.category",
            "site.resource",
            "site.searchable",
            "site.rss",
            "site.test",
            "site.statistics",
            "site.statistic",
        ],
    ),
    (
        &[("manage", Some("manage.downloading"))],
        &["download.history.delete"],
    ),
    (
        &[("manage", Some("manage.history"))],
        &[
            "transfer.history",
            "transfer.history.delete",
            "transfer.history.replan",
            "transfer.queue",
            "transfer.queue.delete",
            "transfer.name",
            "transfer.target_path",
            "transfer.manual_history",
            "transfer.episode_format.recommend",
            "transfer.manual_reviews",
            "transfer.manual_review",
            "transfer.manual_review.resolve",
            "transfer.ai_queue.list",
            "transfer.ai_queue.claim",
            "transfer.ai_queue.resolve",
        ],
    ),
    (
        &[("manage", Some("manage.filemanager"))],
        &[
            "storage.list",
            "storage.settings",
            "storage.mkdir",
            "storage.rename",
            "storage.delete",
            "transfer.file",
            "media.scrape",
        ],
    ),
    // 以下只用于网页接口，不在 MCP 的操作目录里。
    (&[("manage", None)], &["media.select"]),
    (
        &[("manage", Some("manage.downloading"))],
        &["download.manage"],
    ),
    (&[("manage", Some("manage.site"))], &["site.get"]),
];

fn feature_label(feature: &str) -> &str {
    match feature {
        "search.resource" => "资源搜索",
        "subscribe.movie" => "电影订阅",
        "subscribe.tv" => "电视剧订阅",
        "manage.downloading" => "正在下载",
        "manage.history" => "历史记录",
        "manage.filemanager" => "文件管理",
        "manage.site" => "站点管理",
        other => other,
    }
}

fn category_label(category: &str) -> &str {
    match category {
        "search" => "资源搜索与媒体资料",
        "subscribe" => "订阅管理",
        "manage" => "系统管理（站点/下载/历史/文件等受托管理项）",
        other => other,
    }
}

fn subscribe_feature(media_type: Option<&str>) -> Option<&'static str> {
    match mp_config::py_strip(media_type?).to_lowercase().as_str() {
        "movie" | "电影" => Some("subscribe.movie"),
        "tv" | "电视剧" => Some("subscribe.tv"),
        _ => None,
    }
}

/// 操作需要的权限；没有登记的操作为 `None`（只允许超级管理员）。
#[must_use]
pub fn web_requirements(
    operation_id: &str,
) -> Option<&'static [(&'static str, Option<&'static str>)]> {
    REQUIREMENTS
        .iter()
        .find(|(_, operations)| operations.contains(&operation_id))
        .map(|(requirements, _)| *requirements)
}

/// 网页用户能否执行指定的业务操作，不能时返回说明；新增与修改订阅按 `media_type` 细分到电影、电视剧。
pub fn authorize_web_operation(
    is_superuser: bool,
    permissions: Option<&Value>,
    operation_id: &str,
    media_type: Option<&str>,
) -> Result<(), String> {
    if is_superuser {
        return Ok(());
    }
    let requirements = web_requirements(operation_id)
        .ok_or_else(|| format!("权限不足：操作 {operation_id} 仅允许系统管理员执行"))?;
    let allowed = |category, feature| has_web_permission(false, permissions, category, feature);
    if matches!(operation_id, "subscription.add" | "subscription.update")
        && let Some(feature) = subscribe_feature(media_type)
    {
        return if allowed("subscribe", Some(feature)) {
            Ok(())
        } else {
            Err(format!(
                "权限不足：当前账号未开通「{}」权限，无法执行操作 {operation_id}",
                feature_label(feature)
            ))
        };
    }
    if requirements.is_empty()
        || requirements
            .iter()
            .any(|(category, feature)| allowed(category, *feature))
    {
        return Ok(());
    }
    let mut labels: Vec<String> = Vec::new();
    for (category, feature) in requirements {
        let label = feature.map_or_else(|| category_label(category), feature_label);
        let label = format!("「{label}」");
        if !labels.contains(&label) {
            labels.push(label);
        }
    }
    Err(format!(
        "权限不足：当前账号缺少{}权限，无法执行操作 {operation_id}",
        labels.join("或")
    ))
}
