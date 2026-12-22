//! 站点下载协议规则（`IndexerModule` 的协议分发与 `app/modules/indexer/download.py`）。

use std::sync::LazyLock;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockModeEncrypt as _, KeyIvInit as _};
use hmac::{Hmac, KeyInit as _, Mac as _};
use mp_torrent::helper::SiteProtocol;
use mp_torrent::identity::{self, ResourceRef};
use mp_torrent::pyurl::{self, Netloc, UrlError, urljoin};
use mp_torrent::resource::ResourceIdentity;
use regex::Regex;
use serde_json::{Map, Value};
use sha2::Sha256;

use crate::value::{py_str, truthy};

/// 路径匹配（Python `re.fullmatch`；种子 ID 只认 ASCII 数字）。
struct PathRule(Regex);

impl PathRule {
    fn new(pattern: &str) -> Self {
        Self(Regex::new(&format!("^(?:{pattern})$")).expect("正则合法"))
    }

    fn id(&self, path: &str) -> Option<String> {
        self.0.captures(path).map(|c| c[1].to_owned())
    }
}

static MTORRENT_DETAIL: LazyLock<PathRule> = LazyLock::new(|| PathRule::new(r"/detail/([0-9]+)/?"));
static TTG_DETAIL: LazyLock<PathRule> = LazyLock::new(|| PathRule::new(r"/t/([0-9]+)/?"));
static TTG_DOWNLOAD: LazyLock<PathRule> = LazyLock::new(|| PathRule::new(r"/dl/([0-9]+)/[^/]+/?"));
static TTG_PAR_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^vvv([1-9][0-9]*)(?:$|[^0-9])").expect("正则合法"));
static COLAPT_DETAIL: LazyLock<PathRule> =
    LazyLock::new(|| PathRule::new(r"/torrents/([1-9][0-9]*)/?"));
static COLAPT_DOWNLOAD: LazyLock<PathRule> =
    LazyLock::new(|| PathRule::new(r"/downloads/[A-Za-z0-9_-]+/([1-9][0-9]*)"));

const TTG_HOST: &str = "totheglory.im";
const COLAPT_HOST: &str = "colapt.com";

struct Parts {
    host: String,
    path: String,
    query: String,
}

impl Parts {
    fn new(url: &str) -> Result<Self, UrlError> {
        let split = pyurl::urlsplit_raw(url)?;
        Ok(Self {
            host: Netloc(split.netloc.as_deref().unwrap_or(""))
                .hostname()
                .unwrap_or_default(),
            path: split.path,
            query: split.query.unwrap_or_default(),
        })
    }

    fn on(&self, host: &str) -> bool {
        self.host == host
            || self
                .host
                .strip_suffix(host)
                .is_some_and(|prefix| prefix.ends_with('.'))
    }
}

/// TTG RSS 直链的 `par` 参数（base64，明文以 `vvv{id}` 开头）。
fn ttg_rss_torrent_id(query: &str) -> Option<String> {
    let values = pyurl::query_values(query, "par");
    let [value] = values.as_slice() else {
        return None;
    };
    let raw = mp_config::py_strip(value);
    if raw.is_empty() {
        return None;
    }
    let padded = format!("{raw}{}", "=".repeat((4 - raw.chars().count() % 4) % 4));
    let decoded = String::from_utf8(STANDARD.decode(padded).ok()?).ok()?;
    TTG_PAR_ID.captures(&decoded).map(|c| c[1].to_owned())
}

/// 专站路径中的稳定种子 ID（`_TORRENT_PATH_ADAPTERS`：馒头详情页、TTG、ColaPT）。
fn path_torrent_id(parts: &Parts) -> Option<String> {
    if let Some(id) = MTORRENT_DETAIL.id(&parts.path) {
        return Some(id);
    }
    if parts.on(TTG_HOST) {
        let id = TTG_DETAIL
            .id(&parts.path)
            .or_else(|| TTG_DOWNLOAD.id(&parts.path));
        if id.is_some() {
            return id;
        }
        if parts.path == "/rssdd.php" {
            return ttg_rss_torrent_id(&parts.query);
        }
    }
    if parts.on(COLAPT_HOST) {
        return COLAPT_DETAIL
            .id(&parts.path)
            .or_else(|| COLAPT_DOWNLOAD.id(&parts.path));
    }
    None
}

fn is_http(url: &str) -> bool {
    url.starts_with("http://") || url.starts_with("https://")
}

/// `torrent_resource_identity`：通用字段优先，专站路径补充旧详情页与签名地址的种子身份。
#[must_use]
pub fn torrent_resource_identity(torrent: &ResourceRef) -> Option<(String, String)> {
    let explicit = [&torrent.torrent_id, &torrent.info_hash]
        .iter()
        .any(|v| v.as_deref().is_some_and(|v| !v.is_empty()));
    if explicit && !torrent.site_label().is_empty() {
        return identity::resource_identity(torrent);
    }
    for url in [&torrent.page_url, &torrent.enclosure] {
        let Some(url) = url.as_deref().filter(|u| is_http(u)) else {
            continue;
        };
        let generic = identity::resource_identity(&ResourceRef {
            site: torrent.site,
            site_name: torrent.site_name.clone(),
            page_url: Some(url.to_owned()),
            ..ResourceRef::default()
        });
        if generic.is_some() {
            return generic;
        }
        let Ok(parts) = Parts::new(url) else {
            continue;
        };
        if let Some(id) = path_torrent_id(&parts) {
            let mut label = torrent.site_label();
            if label.is_empty() {
                label = pyurl::urlsplit_raw(url)
                    .ok()
                    .and_then(|split| split.netloc)
                    .unwrap_or_default();
            }
            return Some((label, format!("id={id}")));
        }
    }
    None
}

/// `is_expiring_download_url`：通用查询签名，或 TTG、ColaPT 的路径票据。
#[must_use]
pub fn is_expiring_download_url(url: Option<&str>) -> bool {
    if identity::is_expiring_download_url(url) {
        return true;
    }
    let Some(url) = url.filter(|u| is_http(u)) else {
        return false;
    };
    let Ok(parts) = Parts::new(url) else {
        return false;
    };
    let present = |name| !pyurl::query_values(&parts.query, name).is_empty();
    (parts.on(TTG_HOST) && TTG_DOWNLOAD.id(&parts.path).is_some())
        || (parts.on(COLAPT_HOST)
            && COLAPT_DOWNLOAD.id(&parts.path).is_some()
            && present("exp")
            && present("sig"))
}

/// 可乐详情页或签名下载路径中的种子 ID；其他站点或路径为 `None`。
pub(crate) fn colapt_torrent_id(url: &str) -> Option<String> {
    let parts = Parts::new(url).ok().filter(|p| p.on(COLAPT_HOST))?;
    COLAPT_DETAIL
        .id(&parts.path)
        .or_else(|| COLAPT_DOWNLOAD.id(&parts.path))
}

/// 站点协议端口的索引器实现（确认页沿用 `mp-torrent` 的通用实现）。
#[derive(Debug, Clone, Copy, Default)]
pub struct IndexerProtocol;

impl SiteProtocol for IndexerProtocol {
    fn is_expiring_download_url(&self, url: &str) -> bool {
        is_expiring_download_url(Some(url))
    }
}

impl ResourceIdentity for IndexerProtocol {
    fn identity(&self, torrent: &ResourceRef) -> Option<(String, String)> {
        torrent_resource_identity(torrent)
    }
}

/// `is_music_only_indexer`：只有音乐分类的站点不参与搜索与订阅。
#[must_use]
pub fn is_music_only_indexer(indexer: &Value) -> bool {
    if indexer
        .get("media_type")
        .and_then(Value::as_str)
        .is_some_and(|v| mp_config::py_strip(v).to_lowercase() == "music")
    {
        return true;
    }
    let Some(Value::Object(categories)) = indexer.get("category") else {
        return false;
    };
    truthy(categories.get("music"))
        && !truthy(categories.get("movie"))
        && !truthy(categories.get("tv"))
}

/// 按旧配方的可信 API 来源规范化绝对或相对下载结果。
fn normalize_download_url(url: &str, base_url: Option<&str>) -> Result<String, UrlError> {
    let Some(base_url) = base_url.filter(|b| !b.is_empty() && !url.is_empty()) else {
        return Ok(url.to_owned());
    };
    let base = pyurl::urlsplit_raw(base_url)?;
    let (Some(scheme), Some(netloc)) = (
        base.scheme.filter(|s| !s.is_empty()),
        base.netloc.filter(|n| !n.is_empty()),
    ) else {
        return Ok(url.to_owned());
    };
    let parts = pyurl::urlsplit_raw(url)?;
    if parts.netloc.as_deref().is_none_or(str::is_empty) {
        return urljoin(&format!("{}/", base_url.trim_end_matches('/')), url);
    }
    Ok(pyurl::urlunsplit(
        Some(&scheme),
        Some(&netloc),
        &parts.path,
        parts.query.as_deref().filter(|q| !q.is_empty()),
        parts.fragment.as_deref().filter(|f| !f.is_empty()),
    ))
}

/// `parse_download_response`：解释没有声明专用协议的旧换票配方；接口失败或结果缺失时为 `None`。
///
/// # Errors
///
/// 结果地址无法切分（Python `ValueError`）。
pub fn parse_download_response(
    params: &Map<String, Value>,
    status: Option<u16>,
    payload: &Value,
    response_text: Option<&str>,
) -> Result<Option<String>, UrlError> {
    if status.is_none_or(|s| s >= 400) {
        return Ok(None);
    }
    let Some(result) = params.get("result").filter(|v| truthy(Some(v))) else {
        return Ok(response_text.map(str::to_owned));
    };
    if let Some(success) = params.get("success").filter(|v| truthy(Some(v)))
        && !truthy(payload.get(py_str(success)))
    {
        return Ok(None);
    }
    let mut data = payload;
    for key in py_str(result).split('.') {
        match data
            .get(key)
            .filter(|v| data.is_object() && truthy(Some(v)))
        {
            Some(next) => data = next,
            None => return Ok(None),
        }
    }
    let base_url = params.get("result_base_url");
    if let (Some(path), Some(query)) = (
        params.get("result_path").filter(|v| truthy(Some(v))),
        params.get("result_query_param").filter(|v| truthy(Some(v))),
    ) {
        let Some(query) = query.as_str() else {
            return Ok(None);
        };
        let base = base_url.map_or_else(|| "None".to_owned(), py_str);
        let url = urljoin(
            &format!("{}/", base.trim_end_matches('/')),
            py_str(path).trim_start_matches('/'),
        )?;
        let quote = mp_indexer::pyurl::quote_plus;
        return Ok(Some(format!(
            "{url}?{}={}",
            quote(query),
            quote(&py_str(data))
        )));
    }
    let Some(data) = data.as_str() else {
        return Ok(None);
    };
    let url = normalize_download_url(data, base_url.and_then(Value::as_str))?;
    tracing::info!("已获取到站点临时下载地址");
    Ok(Some(url))
}

/// 站点加密载荷的密钥长度不是 AES 支持的 16、24 或 32 字节。
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("Incorrect AES key length ({0} bytes)")]
pub struct KeyLengthError(pub usize);

/// `encrypt_site_payload`：带 IV、MAC 与 Base64 包装的 AES-CBC 载荷（`NexusPHP` 兼容，随机 IV）。
///
/// # Errors
///
/// 见 [`KeyLengthError`]。
///
/// # Panics
///
/// 系统随机源不可用。
pub fn encrypt_site_payload(data: &str, key: &[u8]) -> Result<String, KeyLengthError> {
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).expect("系统随机源不可用");
    encrypt_site_payload_with_iv(data, key, &iv)
}

/// 同 [`encrypt_site_payload`]，使用给定 IV（契约回放用）。
///
/// # Errors
///
/// 见 [`KeyLengthError`]。
///
/// # Panics
///
/// 不会：HMAC 接受任意长度的密钥。
pub fn encrypt_site_payload_with_iv(
    data: &str,
    key: &[u8],
    iv: &[u8; 16],
) -> Result<String, KeyLengthError> {
    let bad = |_| KeyLengthError(key.len());
    let data = data.as_bytes();
    let ciphertext = match key.len() {
        16 => cbc::Encryptor::<aes::Aes128>::new_from_slices(key, iv)
            .map_err(bad)?
            .encrypt_padded_vec::<Pkcs7>(data),
        24 => cbc::Encryptor::<aes::Aes192>::new_from_slices(key, iv)
            .map_err(bad)?
            .encrypt_padded_vec::<Pkcs7>(data),
        _ => cbc::Encryptor::<aes::Aes256>::new_from_slices(key, iv)
            .map_err(bad)?
            .encrypt_padded_vec::<Pkcs7>(data),
    };
    let iv = STANDARD.encode(iv);
    let value = STANDARD.encode(ciphertext);
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC 接受任意长度的密钥");
    mac.update(iv.as_bytes());
    mac.update(value.as_bytes());
    let mac = hex::encode(mac.finalize().into_bytes());
    // 字段都是 ASCII，按 Python `json.dumps` 默认分隔符拼接。
    Ok(STANDARD.encode(format!(
        r#"{{"iv": "{iv}", "value": "{value}", "mac": "{mac}", "tag": ""}}"#
    )))
}
