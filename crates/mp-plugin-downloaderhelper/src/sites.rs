//! 由 Tracker 地址推出站点标签（Python `__consult_site_tag_by_tracker` 与域名函数）。

use mp_site::domain::split_netloc;
use serde_json::Value;

use crate::config::Config;
use crate::host::{HostResult, Site, Sites};
use crate::torrent::text;

/// 按两级处理的根域名。
const MULTI_LEVEL_ROOTS: [&str; 4] = ["edu.cn", "com.cn", "net.cn", "org.cn"];
/// 内置的 Tracker 映射，优先级低于用户填写的。
const DEFAULT_MAPPINGS: [(&str, &str); 4] = [
    ("chdbits.xyz", "ptchdbits.co"),
    ("agsvpt.trackers.work", "agsvpt.com"),
    ("tracker.cinefiles.info", "audiences.me"),
    ("hhan.club", "hhanclub.top"),
];

fn under(domain: &str, parent: &str) -> bool {
    domain
        .strip_suffix(parent)
        .is_some_and(|rest| rest.ends_with('.'))
}

fn multi_level_root(domain: &str) -> Option<&'static str> {
    MULTI_LEVEL_ROOTS
        .into_iter()
        .find(|root| under(domain, root))
}

/// 是不是一个域名：至少两级，多级根域名本身不算。
pub(crate) fn is_valid_domain(domain: &str) -> bool {
    !domain.is_empty()
        && domain.split('.').count()
            > if multi_level_root(domain).is_some() {
                2
            } else {
                1
            }
}

fn main_domain(domain: &str) -> Option<String> {
    let parts: Vec<&str> = domain.split('.').collect();
    let levels = if multi_level_root(domain).is_some() {
        3
    } else {
        2
    };
    (parts.len() >= 2).then(|| parts[parts.len().saturating_sub(levels)..].join("."))
}

/// 主域名的第一段。
fn keyword(domain: &str) -> Option<String> {
    let main = main_domain(domain)?;
    let first = main.split('.').next()?;
    (!first.is_empty()).then(|| first.to_owned())
}

/// 地址里的域名，不含端口与账号。
fn domain_of(url: &str) -> Option<String> {
    let (_, netloc) = split_netloc(url).ok()?;
    let host = netloc.rsplit('@').next()?.split(':').next()?;
    (!host.is_empty()).then(|| host.to_owned())
}

/// 任务的 Tracker 地址：没有时取磁力链接里的第一个。地址里可能有 passkey，不能写进日志。
pub(crate) fn tracker_of(torrent: &Value) -> Option<String> {
    let tracker = text(torrent, "tracker");
    if !tracker.is_empty() {
        return Some(tracker);
    }
    let magnet = text(torrent, "magnet_uri");
    let (_, query) = magnet.split_once('?')?;
    let query = query.split('#').next()?;
    let values = query.split('&').filter_map(|pair| pair.strip_prefix("tr="));
    let first = values.into_iter().find(|value| !value.is_empty())?;
    Some(decode(first))
}

fn decode(text: &str) -> String {
    let mut out = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let hex = |at: usize| tail.get(at).and_then(|byte| char::from(*byte).to_digit(16));
        rest = tail;
        match (byte, hex(0), hex(1)) {
            (b'%', Some(high), Some(low)) => {
                out.push(u8::try_from(high * 16 + low).unwrap_or_default());
                rest = &tail[2..];
            }
            (b'+', ..) => out.push(b' '),
            _ => out.push(byte),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mapped(config: &Config, tracker: &str) -> Option<String> {
    let find = |mappings: &[(&str, &str)]| {
        let exact = mappings.iter().find(|(known, _)| *known == tracker);
        let found = exact.or_else(|| mappings.iter().find(|(known, _)| under(tracker, known)));
        found.map(|(_, site)| (*site).to_owned())
    };
    let own: Vec<(&str, &str)> = config
        .trackers
        .iter()
        .map(|(tracker, site)| (tracker.as_str(), site.as_str()))
        .collect();
    find(&own).or_else(|| find(&DEFAULT_MAPPINGS))
}

/// 对站点标签的建议。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Advice {
    /// 应有的站点标签。
    pub(crate) tag: Option<String>,
    /// 同一站点按别的写法得到的标签，不含 `tag`。
    pub(crate) others: Vec<String>,
    /// 以站点名称为内容的标签；没有匹配到站点时为空。
    pub(crate) by_name: Option<String>,
}

/// 按 Tracker 地址给出站点标签。查询站点失败时返回错误，这一次不动站点标签。
pub(crate) async fn advise(
    config: &Config,
    sites: &dyn Sites,
    tracker: &str,
) -> HostResult<Advice> {
    let Some(domain) = domain_of(tracker) else {
        return Ok(Advice::default());
    };
    let tag_of = |name: &str| format!("{}{name}", config.tag_prefix);
    let mut others: Vec<String> = keyword(&domain).iter().map(|name| tag_of(name)).collect();
    let mut site: Option<Site> = sites.site(&domain).await?;
    if site.is_none()
        && let Some(main) = main_domain(&domain).filter(|main| *main != domain)
    {
        site = sites.site(&main).await?;
    }
    let mut mapping = None;
    if site.is_none()
        && let Some(target) = mapped(config, &domain)
    {
        site = sites.site(&target).await?;
        others.extend(keyword(&target).iter().map(|name| tag_of(name)));
        mapping = Some(target);
    }
    let mut by_name = None;
    let tag = if let Some(site) = site {
        by_name = Some(site.name.as_str())
            .filter(|name| !name.is_empty())
            .map(tag_of);
        let by_keyword = domain_of(&site.url)
            .and_then(|domain| keyword(&domain))
            .map(|name| tag_of(&name));
        others.extend(by_name.iter().chain(&by_keyword).cloned());
        if config.site_name_priority {
            by_name.clone()
        } else {
            by_keyword
        }
    } else {
        keyword(mapping.as_deref().unwrap_or(&domain)).map(|name| tag_of(&name))
    };
    let mut seen = Vec::new();
    others.retain(|other| {
        let keep = Some(other) != tag.as_ref() && !seen.contains(other);
        seen.push(other.clone());
        keep
    });
    Ok(Advice {
        tag,
        others,
        by_name,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        for (domain, valid, main, key) in [
            (
                "tracker.alpha.example",
                true,
                Some("alpha.example"),
                Some("alpha"),
            ),
            ("pt.site.edu.cn", true, Some("site.edu.cn"), Some("site")),
            ("edu.cn", true, Some("edu.cn"), Some("edu")),
            ("localhost", false, None, None),
            ("", false, None, None),
        ] {
            assert_eq!(is_valid_domain(domain), valid, "{domain}");
            assert_eq!(main_domain(domain).as_deref(), main, "{domain}");
            assert_eq!(keyword(domain).as_deref(), key, "{domain}");
        }
        assert!(under("a.b.c", "b.c") && !under("ab.c", "b.c") && !under("b.c", "b.c"));
    }

    /// 地址里的账号不会成为标签。
    #[test]
    fn accounts_are_not_domains() {
        let found = domain_of("https://some.user:pass@tracker.alpha.example:8443/announce");
        assert_eq!(found.as_deref(), Some("tracker.alpha.example"));
        assert_eq!(domain_of("https://[bad/announce"), None);
        assert_eq!(domain_of(""), None);
    }

    #[test]
    fn trackers_come_from_the_task_or_its_magnet() {
        let of = |torrent: serde_json::Value| tracker_of(&torrent);
        let magnet = "magnet:?xt=urn:btih:x&dn=a%20b&tr=https%3A%2F%2Ft.example%2Fa+b&tr=other";
        assert_eq!(
            of(serde_json::json!({"tracker": "", "magnet_uri": magnet})).as_deref(),
            Some("https://t.example/a b")
        );
        assert_eq!(
            of(serde_json::json!({"tracker": "x", "magnet_uri": magnet})).as_deref(),
            Some("x")
        );
        assert_eq!(
            of(serde_json::json!({"tracker": "", "magnet_uri": "magnet:?xt=1"})),
            None
        );
    }
}
