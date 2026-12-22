//! 站点凭据只留在服务端：输出资源时去掉 Cookie、加密下载地址，提交下载时还原。
//!
//! 与 Python 不同（所有者 2026-12-22 决定）：Python 把 `site_cookie` 和原始 `enclosure` 随资源发给前端，再由前端原样
//! 交回；下载地址里常带 passkey 或 API 密钥（换票配方的 base64 只是编码，不是加密）。
//!
//! - 搜索结果的 `site_cookie` 置空，`enclosure` 换成加密串（[`Sealer`]）。前端只把它当标识并原样交回，因此同一地址
//!   总是得到同一个串。
//! - 站点资源浏览只对能查看站点凭据的用户开放，页面要直接打开下载地址，只去掉 Cookie。
//! - 下载请求交回加密串时解开，交来原始地址时照旧使用；缺少 Cookie 时由服务端补上。请求里的站点与原始地址都可以伪造，
//!   只在地址是服务端发出的，或能确认属于该站点时才补，避免把 Cookie 发往别处。

use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use mp_auth::service::AuthService;
use mp_site::model::SiteRecord;
use mp_torrent::resource::credential_origin;
use ring::aead::{AES_256_GCM, Aad, LessSafeKey, NONCE_LEN, Nonce, UnboundKey};
use ring::hmac;
use serde_json::{Map, Value};

use crate::AppState;
use crate::response::ApiError;

const COOKIE: &str = "site_cookie";
const ENCLOSURE: &str = "enclosure";
/// 加密串的前缀；不是合法的下载地址写法，不会与原始地址混淆。
const PREFIX: &str = "mp-sealed:";
/// 加密串解不开时的提示：服务端密钥已更换（未固定 `SECRET_KEY` 时重启即更换），或内容被改动。
pub(crate) const EXPIRED: &str = "下载地址已失效，请重新搜索后再下载";

fn text<'a>(torrent: &'a Map<String, Value>, name: &str) -> Option<&'a str> {
    torrent
        .get(name)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

/// 加密串绑定的站点编号。
fn site_id(torrent: &Map<String, Value>) -> Option<i64> {
    torrent.get("site").and_then(Value::as_i64)
}

fn context(site: Option<i64>) -> Vec<u8> {
    site.map_or_else(Vec::new, |id| id.to_be_bytes().to_vec())
}

/// 下载地址的加密与还原（AES-256-GCM）。
///
/// 密钥由 `SECRET_KEY` 派生。随机数取自站点编号与地址的 HMAC，同一地址得到同一个串，不同地址不会共用随机数。
#[derive(Clone)]
pub(crate) struct Sealer {
    key: LessSafeKey,
    nonce: hmac::Key,
}

impl Sealer {
    pub(crate) fn new(service: &AuthService) -> Result<Self, ApiError> {
        Self::from_secret(&service.settings().secret_key)
            .ok_or_else(|| ApiError::internal(&"下载地址加密密钥不可用"))
    }

    pub(crate) fn from_secret(secret: &str) -> Option<Self> {
        let root = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
        let key = hmac::sign(&root, b"moviepilot/enclosure/key");
        let nonce = hmac::sign(&root, b"moviepilot/enclosure/nonce");
        Some(Self {
            key: LessSafeKey::new(UnboundKey::new(&AES_256_GCM, key.as_ref()).ok()?),
            nonce: hmac::Key::new(hmac::HMAC_SHA256, nonce.as_ref()),
        })
    }

    fn seal(&self, site: Option<i64>, enclosure: &str) -> Option<String> {
        let context = context(site);
        let mut tagged = hmac::Context::with_key(&self.nonce);
        tagged.update(&[u8::from(site.is_some())]);
        tagged.update(&context);
        tagged.update(enclosure.as_bytes());
        let nonce: [u8; NONCE_LEN] = tagged.sign().as_ref()[..NONCE_LEN].try_into().ok()?;
        let mut data = enclosure.as_bytes().to_vec();
        self.key
            .seal_in_place_append_tag(
                Nonce::assume_unique_for_key(nonce),
                Aad::from(context),
                &mut data,
            )
            .ok()?;
        let sealed = [nonce.as_slice(), &data].concat();
        Some(format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(sealed)))
    }

    fn open(&self, site: Option<i64>, sealed: &str) -> Option<String> {
        let mut data = URL_SAFE_NO_PAD.decode(sealed.strip_prefix(PREFIX)?).ok()?;
        let (nonce, body) = data.split_at_mut_checked(NONCE_LEN)?;
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        let plain = self
            .key
            .open_in_place(nonce, Aad::from(context(site)), body)
            .ok()?;
        String::from_utf8(plain.to_vec()).ok()
    }

    /// 去掉一条搜索结果（`Context.to_dict()`）中的站点凭据。
    pub(crate) fn hide(&self, context: &mut Map<String, Value>) {
        let Some(Value::Object(torrent)) = context.get_mut("torrent_info") else {
            return;
        };
        hide_cookie(torrent);
        let site = site_id(torrent);
        if let Some(enclosure) = text(torrent, ENCLOSURE) {
            // 加密失败时宁可不给地址，也不发出原文。
            let sealed = self.seal(site, enclosure).map_or(Value::Null, Value::from);
            torrent.insert(ENCLOSURE.into(), sealed);
        }
    }
}

/// 置空种子字段中的站点 Cookie；字段本身保留。
pub(crate) fn hide_cookie(torrent: &mut Map<String, Value>) {
    if let Some(cookie) = torrent.get_mut(COOKIE) {
        *cookie = Value::Null;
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

/// 还原下载请求中的资源：解开加密的下载地址，并补上缺少的站点 Cookie。
///
/// # Errors
///
/// 加密的下载地址解不开时，返回给用户的提示。
pub(crate) async fn restore(
    state: &AppState,
    service: &Arc<AuthService>,
    torrent: &mut Map<String, Value>,
) -> Result<(), &'static str> {
    let Some(mut enclosure) = text(torrent, ENCLOSURE).map(str::to_owned) else {
        return Ok(());
    };
    let issued = enclosure.starts_with(PREFIX);
    if issued {
        enclosure = Sealer::new(service)
            .ok()
            .and_then(|sealer| sealer.open(site_id(torrent), &enclosure))
            .ok_or(EXPIRED)?;
        torrent.insert(ENCLOSURE.into(), enclosure.clone().into());
    }
    restore_cookie(state, service, torrent, &enclosure, issued).await;
    Ok(())
}

/// 为缺少 Cookie 的直接下载补上站点 Cookie 与缺失的 UA；`issued` 表示地址由服务端发出。
///
/// 磁力链与换票下载不使用 Cookie；没有站点编号的由种子下载服务按来源匹配。
async fn restore_cookie(
    state: &AppState,
    service: &Arc<AuthService>,
    torrent: &mut Map<String, Value>,
    enclosure: &str,
    issued: bool,
) {
    if text(torrent, COOKIE).is_some() || credential_origin(Some(enclosure)).is_none() {
        return;
    }
    let Some(site_id) = site_id(torrent) else {
        return;
    };
    let Some(site) = site(service, site_id).await else {
        return;
    };
    let Some(cookie) = site.cookie.clone().filter(|cookie| !cookie.is_empty()) else {
        return;
    };
    let trusted = issued
        || belongs(enclosure, &site.url)
        || definition_url(state, &site)
            .await
            .is_some_and(|url| belongs(enclosure, &url));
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
    use serde_json::json;

    use super::*;

    const URL: &str = "https://pt.example/download.php?id=1&passkey=secret";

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

    #[test]
    fn sealed_addresses_are_stable_and_bound_to_the_site() {
        let sealer = Sealer::from_secret("k1").unwrap();
        for url in [
            URL,
            "[eyJ4LWFwaS1rZXkiOiAic2VjcmV0In0=]https://pt.example/api",
            "magnet:?xt=urn:btih:0&tr=x",
            "中文",
        ] {
            for site in [Some(1), Some(0), None] {
                let hidden = sealer.seal(site, url).unwrap();
                assert_eq!(sealer.seal(site, url).unwrap(), hidden);
                assert_eq!(sealer.open(site, &hidden).as_deref(), Some(url));
                assert_eq!(sealer.open(Some(2), &hidden), None);
            }
        }
        let hidden = sealer.seal(Some(1), URL).unwrap();
        assert_ne!(sealer.seal(Some(2), URL).unwrap(), hidden);
        assert_ne!(
            sealer.seal(Some(1), "https://pt.example/2").unwrap(),
            hidden
        );
        assert_eq!(sealer.open(None, &hidden), None);
        let other = Sealer::from_secret("k2").unwrap();
        assert_eq!(other.open(Some(1), &hidden), None);

        let mut raw = URL_SAFE_NO_PAD
            .decode(hidden.strip_prefix(PREFIX).unwrap())
            .unwrap();
        for at in 0..raw.len() {
            raw[at] ^= 1;
            let forged = format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(&raw));
            assert_eq!(sealer.open(Some(1), &forged), None, "第 {at} 字节");
            raw[at] ^= 1;
        }
        for broken in ["", PREFIX, "mp-sealed:AAAA", "mp-sealed:?", URL] {
            assert_eq!(sealer.open(Some(1), broken), None, "{broken}");
        }
    }

    #[test]
    fn hiding_keeps_the_shape() {
        let sealer = Sealer::from_secret("k").unwrap();
        let mut context = json!({"torrent_info": {"site": 1, "site_cookie": "uid=1", "site_ua": "ua",
            "enclosure": URL, "title": "t"}, "media_info": null});
        sealer.hide(context.as_object_mut().unwrap());
        assert_eq!(
            context["torrent_info"]["enclosure"],
            json!(sealer.seal(Some(1), URL).unwrap())
        );
        context["torrent_info"]["enclosure"] = Value::Null;
        let expected = json!({"torrent_info": {"site": 1, "site_cookie": null, "site_ua": "ua",
            "enclosure": null, "title": "t"}, "media_info": null});
        assert_eq!(context, expected);
        for mut same in [
            json!({"torrent_info": null}),
            json!({}),
            json!({"torrent_info": {"site": 1, "enclosure": ""}}),
            json!({"torrent_info": {"enclosure": null}}),
        ] {
            let before = same.clone();
            sealer.hide(same.as_object_mut().unwrap());
            assert_eq!(same, before);
        }
    }
}
