//! 分集图：要不要传、下载与检查。

use std::sync::LazyLock;
use std::time::Duration;

use mp_http::{ClientOptions, HttpClient, HttpError, Method, RequestOptions, Url};
use mp_scrape::artwork::normalize_artwork;
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::host::HostSettings;

/// 一张图片的大小上限。
pub const MAX_IMAGE_BYTES: usize = 20 * 1024 * 1024;
/// 下载一张图片的时限。
const TIMEOUT: Duration = Duration::from_mins(1);

static STILL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^/[A-Za-z0-9][A-Za-z0-9._-]*$").unwrap_or_else(|_| unreachable!())
});

/// 给一个条目传过的图，存在这部剧的数据里。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placed {
    /// TMDB 的图片路径。
    pub still: String,
    /// 正要传，还没有确认传完：当时的主图标签。
    pub pending: Option<String>,
}

impl Placed {
    /// 从数据读出。
    #[must_use]
    pub fn from_value(value: &Value) -> Option<Self> {
        let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        Some(Self {
            still: text("still")?,
            pending: text("pending"),
        })
    }

    /// 存进数据的样子。
    #[must_use]
    pub fn to_value(&self) -> Value {
        let mut value = Map::from_iter([("still".to_owned(), json!(self.still))]);
        if let Some(tag) = &self.pending {
            value.insert("pending".to_owned(), json!(tag));
        }
        value.into()
    }
}

/// 要不要给条目传这张图。`tag` 是现在的主图标签，`moved` 表示这一次改写了标题、简介或季集号。
///
/// - 没有图：传；
/// - 有图：上次没有传完、图也没有换过的，接着传；这一次改写了内容、而且上次传的不是同一张的，传；其余不动。
///
/// 内容没有改写就说明图与内容本来就是一套，或者所有者自己换过，都不该盖掉。
#[must_use]
pub fn wanted(still: &str, tag: Option<&str>, placed: Option<&Placed>, moved: bool) -> bool {
    let Some(tag) = tag else {
        return true;
    };
    match placed {
        Some(placed) if placed.pending.as_deref() == Some(tag) => true,
        Some(placed) if placed.pending.is_none() && placed.still == still => false,
        _ => moved,
    }
}

/// 检查过的图片。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Image {
    /// 内容。
    pub bytes: Vec<u8>,
    /// 后缀，`.jpg` 或 `.png`。
    pub suffix: &'static str,
}

impl Image {
    /// 类型。
    #[must_use]
    pub fn mime(&self) -> &'static str {
        if self.suffix == ".png" {
            "image/png"
        } else {
            "image/jpeg"
        }
    }
}

/// 图片地址；只能是配置的域名下的一个文件名。
fn address(domain: &str, still: &str) -> Result<String, String> {
    if !STILL_PATH.is_match(still) {
        return Err("分集图的路径不对".to_owned());
    }
    let url = format!("https://{domain}/t/p/original{still}");
    let parsed = Url::parse(&url).ok().filter(|url| {
        url.path() == format!("/t/p/original{still}")
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    });
    parsed
        .map(|_| url)
        .ok_or_else(|| "设置里的 TMDB 图片域名不对".to_owned())
}

/// 下载一张分集图并确认是图片。不跟随重定向，只从配置的域名取。
///
/// # Errors
///
/// 地址不对、下载失败、太大，或者不是 JPEG、PNG、WebP。
pub async fn download(settings: &HostSettings, still: &str) -> Result<Image, String> {
    let url = address(&settings.image_domain, still)?;
    let client = HttpClient::new(ClientOptions {
        proxy: settings.proxy.clone(),
        follow_redirects: false,
        ..ClientOptions::default()
    });
    let options = RequestOptions {
        timeout: Some(TIMEOUT),
        follow_redirects: Some(false),
        ..RequestOptions::default()
    };
    let failed = |error: HttpError| format!("下载失败：{error}");
    let mut response = client
        .request_stream(Method::GET, &url, options)
        .await
        .map_err(failed)?;
    if response.status() != 200 {
        return Err(format!("下载失败：状态码 {}", response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|error| failed(error.into()))?
    {
        if bytes.len() + chunk.len() > MAX_IMAGE_BYTES {
            return Err(format!("超过 {} MB", MAX_IMAGE_BYTES / 1024 / 1024));
        }
        bytes.extend_from_slice(&chunk);
    }
    match normalize_artwork(&bytes) {
        Ok((bytes, suffix @ (".jpg" | ".png"))) => Ok(Image { bytes, suffix }),
        Ok(_) => Err("不支持 SVG".to_owned()),
        Err(error) => Err(error.message),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_images_are_kept_unless_the_episode_changed() {
        let placed = |still: &str, pending: Option<&str>| {
            Some(Placed {
                still: still.to_owned(),
                pending: pending.map(str::to_owned),
            })
        };
        for (tag, placed, moved, expected, why) in [
            (None, None, false, true, "没有图就补"),
            (None, placed("/a.jpg", None), false, true, "图没了再补"),
            (
                Some("t1"),
                None,
                true,
                true,
                "改写了内容，原来的图是别的集的",
            ),
            (Some("t1"), None, false, false, "内容没有变，图不动"),
            (
                Some("t1"),
                placed("/a.jpg", None),
                true,
                false,
                "同一张不重复传",
            ),
            (
                Some("t1"),
                placed("/a.jpg", None),
                false,
                false,
                "同一张不重复传",
            ),
            (Some("t1"), placed("/b.jpg", None), true, true, "换了一集"),
            (
                Some("t1"),
                placed("/b.jpg", None),
                false,
                false,
                "TMDB 换了图，内容没有变",
            ),
            (
                Some("t1"),
                placed("/a.jpg", Some("t1")),
                false,
                true,
                "上次没有传完",
            ),
            (
                Some("t2"),
                placed("/a.jpg", Some("t1")),
                false,
                false,
                "传完了没记上，或者所有者换过",
            ),
            (
                Some("t2"),
                placed("/a.jpg", Some("t1")),
                true,
                true,
                "又改写了内容",
            ),
            (Some(""), None, false, false, "看不出有没有图"),
        ] {
            assert_eq!(
                wanted("/a.jpg", tag, placed.as_ref(), moved),
                expected,
                "{why}"
            );
        }
        let kept = placed("/a.jpg", Some("t1")).unwrap();
        assert_eq!(Placed::from_value(&kept.to_value()), Some(kept));
        assert_eq!(Placed::from_value(&json!({"pending": "t1"})), None);
    }

    #[test]
    fn addresses_stay_on_the_configured_host() {
        let url = "https://image.tmdb.org/t/p/original/a-1_B.jpg";
        assert_eq!(address("image.tmdb.org", "/a-1_B.jpg").as_deref(), Ok(url));
        for still in [
            "a.jpg",
            "/../a.jpg",
            "//evil.example/a.jpg",
            "/a/b.jpg",
            "/a.jpg?x=1",
            "/a.jpg#x",
            "/",
            "/..",
            "/%2e%2e",
            "/a b.jpg",
            "/a.jpg\n",
        ] {
            assert!(address("image.tmdb.org", still).is_err(), "{still:?}");
        }
        for domain in [
            "",
            "evil.example/x?",
            "user:pass@image.tmdb.org",
            "image.tmdb.org/other",
            "image.tmdb.org#",
            "a b",
        ] {
            assert!(address(domain, "/a.jpg").is_err(), "{domain:?}");
        }
    }
}
