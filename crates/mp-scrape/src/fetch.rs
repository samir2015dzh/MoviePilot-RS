//! 图片下载（Python `_ScrapingHttpAdapter` + `ScrapingChain._download_image_to_temp` 的流式部分）与临时文件。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use mp_http::{ClientOptions, HttpClient, Method, RequestOptions};
use tokio::io::AsyncWriteExt;

use crate::storage::BoxFuture;

/// 豆瓣图片要求的来源页。
const DOUBAN_REFERER: &str = "https://movie.douban.com/";

/// 图片下载端口。
pub trait ImageFetcher: Send + Sync {
    /// 流式下载 `url` 到新建的 `dest`：响应不是 200 时返回 `Ok(false)` 且不创建文件；连接或写入失败为错误
    /// （已创建的文件由调用方清理）。
    fn download<'a>(&'a self, url: &'a str, dest: &'a Path) -> BoxFuture<'a, Result<bool, String>>;
}

/// 基于 [`mp_http`] 的下载实现：浏览器 User-Agent、系统代理，豆瓣图床（`doubanio.com`）带来源页。
#[derive(Debug, Clone)]
pub struct HttpImageFetcher {
    /// 代理地址
    pub proxy: Option<String>,
    /// User-Agent（Python `NORMAL_USER_AGENT`）
    pub user_agent: String,
}

impl HttpImageFetcher {
    /// 按部署配置创建。
    #[must_use]
    pub fn from_settings(settings: &mp_config::Settings) -> Self {
        Self {
            proxy: mp_http::proxy_from_settings(settings),
            user_agent: mp_config::NORMAL_USER_AGENT.to_owned(),
        }
    }
}

impl ImageFetcher for HttpImageFetcher {
    fn download<'a>(&'a self, url: &'a str, dest: &'a Path) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            let client = HttpClient::new(ClientOptions {
                ua: Some(self.user_agent.clone()),
                proxy: self.proxy.clone(),
                referer: url
                    .contains("doubanio.com")
                    .then(|| DOUBAN_REFERER.to_owned()),
                ..ClientOptions::default()
            });
            let mut response = client
                .request_stream(Method::GET, url, RequestOptions::default())
                .await
                .map_err(|err| err.to_string())?;
            if response.status().as_u16() != 200 {
                return Ok(false);
            }
            let mut file = create_file(dest).await.map_err(|err| err.to_string())?;
            while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
                if !chunk.is_empty() {
                    file.write_all(&chunk)
                        .await
                        .map_err(|err| err.to_string())?;
                }
            }
            file.flush().await.map_err(|err| err.to_string())?;
            Ok(true)
        })
    }
}

/// 新建文件，权限 `0o666 & ~umask`（Python 建临时文件后 `chmod(0o666 & ~umask)`）。
pub async fn create_file(path: &Path) -> std::io::Result<tokio::fs::File> {
    let mut options = tokio::fs::OpenOptions::new();
    options.write(true).create_new(true).mode(0o666);
    options.open(path).await
}

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// 在 `dir` 下生成一个尚不存在的临时文件路径（`tmp<随机>` + 后缀，同 `NamedTemporaryFile`）。
#[must_use]
pub fn temp_path(dir: &Path, suffix: &str) -> PathBuf {
    loop {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos());
        let count = COUNTER.fetch_add(1, Ordering::Relaxed);
        let name = format!("tmp{:x}{:x}{:x}{suffix}", std::process::id(), nanos, count);
        let path = dir.join(name);
        if !path.exists() {
            return path;
        }
    }
}

/// 新建临时文件并写入内容，返回路径。
pub async fn write_temp(dir: &Path, suffix: &str, content: &[u8]) -> std::io::Result<PathBuf> {
    loop {
        let path = temp_path(dir, suffix);
        match create_file(&path).await {
            Ok(mut file) => {
                let written = async {
                    file.write_all(content).await?;
                    file.flush().await
                }
                .await;
                if let Err(err) = written {
                    cleanup(Some(&path)).await;
                    return Err(err);
                }
                return Ok(path);
            }
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(err) => return Err(err),
        }
    }
}

/// `_cleanup_temp_file`：存在则删除，失败只记警告。
pub async fn cleanup(path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => tracing::warn!("临时文件清理失败：{} - {err}", path.display()),
    }
}
