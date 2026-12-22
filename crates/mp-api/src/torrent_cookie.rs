//! 站点 Cookie 只留在服务端：输出资源时置空，提交下载时补回。
//!
//! 与 Python 不同（所有者 2026-12-22 决定）：Python 把 `site_cookie` 随资源发给前端，再由前端原样交回。这里前端拿不到
//! Cookie，下载请求缺少时由服务端补上。请求里的站点与下载地址都可以伪造，因此只在能确认地址属于该站点时才补，避免把
//! Cookie 发往别处。

use std::sync::Arc;

use mp_auth::service::AuthService;
use mp_site::model::SiteRecord;
use mp_torrent::resource::credential_origin;
use serde_json::{Map, Value};

use crate::AppState;

const COOKIE: &str = "site_cookie";

fn text<'a>(torrent: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    torrent
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// 置空种子字段中的站点 Cookie；字段本身保留。
pub(crate) fn hide(torrent: &mut Map<String, Value>) {
    if let Some(cookie) = torrent.get_mut(COOKIE) {
        *cookie = Value::Null;
    }
}

/// 置空一条搜索结果（`Context.to_dict()`）中的站点 Cookie。
pub(crate) fn hide_in_context(context: &mut Map<String, Value>) {
    if let Some(Value::Object(torrent)) = context.get_mut("torrent_info") {
        hide(torrent);
    }
}

/// 下载地址是否属于 `base` 所在的站点：同来源，或经默认端口的 HTTPS 访问同一主机及其子域名（`www.` 不计）。
fn belongs(enclosure: &str, base: &str) -> bool {
    let (Some(target), Some(base)) = (
        credential_origin(Some(enclosure)),
        credential_origin(Some(base)),
    ) else {
        return false;
    };
    if target == base {
        return true;
    }
    let (scheme, host, port) = target;
    let root = base.1.strip_prefix("www.").unwrap_or(&base.1);
    scheme == "https"
        && port == 443
        && (host == root
            || host
                .strip_suffix(root)
                .is_some_and(|prefix| prefix.ends_with('.')))
}

async fn site(service: &AuthService, id: i64) -> Option<SiteRecord> {
    let mut conn = service.pool().acquire().await.ok()?;
    mp_site::repository::get(&mut conn, id).await.ok().flatten()
}

/// 站点定义里的地址；资源包不可用时为 `None`。
async fn definition_url(state: &AppState, site: &SiteRecord) -> Option<String> {
    let domain = site.domain.as_deref().filter(|domain| !domain.is_empty())?;
    let indexer = state.sites_api().ok()?.indexer(domain).await.ok()?;
    indexer.get("domain")?.as_str().map(str::to_owned)
}

/// 服务端保存的搜索结果里有没有这个站点的这个下载地址。
async fn searched(
    state: &AppState,
    service: &Arc<AuthService>,
    user_id: i64,
    site_id: i64,
    enclosure: &str,
) -> bool {
    let Ok(search) = state.search_service(service).await else {
        return false;
    };
    let known = |results: &[Value]| {
        results.iter().any(|context| {
            let torrent = &context["torrent_info"];
            torrent["site"].as_i64() == Some(site_id)
                && torrent["enclosure"].as_str() == Some(enclosure)
        })
    };
    if let Ok(Some(context)) = search.state().load_context(Some(user_id)).await
        && let Some(Value::Array(results)) = context.get("results")
        && known(results)
    {
        return true;
    }
    search
        .last_results()
        .await
        .is_ok_and(|results| known(&results))
}

/// 为缺少 Cookie 的直接下载补上站点 Cookie 与缺失的 UA。
///
/// 磁力链与换票下载不使用 Cookie；没有站点编号的由种子下载服务按来源匹配。
pub(crate) async fn restore(
    state: &AppState,
    service: &Arc<AuthService>,
    user_id: i64,
    torrent: &mut Map<String, Value>,
) {
    if text(torrent, COOKIE).is_some() {
        return;
    }
    let Some(enclosure) = text(torrent, "enclosure").map(str::to_owned) else {
        return;
    };
    let Some(site_id) = torrent.get("site").and_then(Value::as_i64) else {
        return;
    };
    if credential_origin(Some(&enclosure)).is_none() {
        return;
    }
    let Some(site) = site(service, site_id).await else {
        return;
    };
    let Some(cookie) = site.cookie.clone().filter(|cookie| !cookie.is_empty()) else {
        return;
    };
    let trusted = belongs(&enclosure, &site.url)
        || definition_url(state, &site)
            .await
            .is_some_and(|url| belongs(&enclosure, &url))
        || searched(state, service, user_id, site_id, &enclosure).await;
    if !trusted {
        tracing::warn!(
            "下载地址不属于站点 {}，未附带站点 Cookie；如下载失败，请重新搜索后再试",
            site.name
        );
        return;
    }
    torrent.insert(COOKIE.into(), cookie.into());
    if text(torrent, "site_ua").is_none()
        && let Some(ua) = site.ua.filter(|ua| !ua.is_empty())
    {
        torrent.insert("site_ua".into(), ua.into());
    }
}

#[cfg(test)]
mod tests {
    use super::belongs;

    #[test]
    fn only_addresses_of_the_site_belong() {
        let base = "https://www.pt.example/";
        for url in [
            "https://www.pt.example/download.php?id=1",
            "https://pt.example/download.php?id=1",
            "https://dl.pt.example/1.torrent",
        ] {
            assert!(belongs(url, base), "{url}");
        }
        for url in [
            "https://evil.example/1",
            "https://evilpt.example/1",
            "https://pt.example.evil.example/1",
            "https://pt.example@evil.example/1",
            "https://user:pass@pt.example/1",
            "http://www.pt.example/1",
            "https://pt.example:8443/1",
            "[e30=]https://pt.example/1",
            "magnet:?xt=urn:btih:0",
            "",
        ] {
            assert!(!belongs(url, base), "{url}");
        }
        assert!(belongs("http://pt.example:81/1", "http://pt.example:81/"));
        assert!(belongs("https://pt.example/1", "http://pt.example/"));
        assert!(!belongs("https://pt.example/1", ""));
    }
}
